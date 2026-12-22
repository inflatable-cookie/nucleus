//! Exact thread snapshots are reusable while their synchronized shell row holds.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{
    HostError, RegisteredProject, RepositoryProject, T3, rpc::closed_row, task_row::RowChildren,
};

const MAX_SNAPSHOTS: usize = 64;
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
const RUN_BACKSTOP: Duration = Duration::from_mins(2);

#[derive(Clone, Copy)]
pub(crate) enum ThreadRead<'a> {
    Observation,
    SentRun(&'a str),
    Exact,
    Stop,
    Inbox,
}

impl ThreadRead<'_> {
    pub(crate) const fn is_exact(self) -> bool {
        matches!(self, Self::Exact | Self::Stop)
    }

    pub(crate) fn reason(self, shell: Option<&ThreadSnapshots>, id: &str) -> &'static str {
        match self {
            Self::Observation => "observation",
            Self::SentRun(message)
                if shell
                    .and_then(|shell| shell.held.get(id))
                    .is_some_and(|held| held.usable_for_run(message) && !held.fresh()) =>
            {
                "sentRunBackstop"
            }
            Self::SentRun(_) => "sentRunEvidence",
            Self::Exact | Self::Stop => "orderedEvidence",
            Self::Inbox => "inboxEvidence",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Leftover {
    pub(crate) request: bool,
    pub(crate) background: bool,
}

pub(crate) struct ShellCustody<'a>(pub &'a Value);

impl<'a> ShellCustody<'a> {
    pub(crate) fn parent(&self) -> Option<&'a str> {
        let lineage = &self.0["lineage"];
        let parent = lineage["parentThreadId"].as_str()?;
        (lineage["rootThreadId"] == parent && lineage["relationshipToParent"] == "subagent")
            .then_some(parent)
    }

    pub(crate) fn background(&self) -> Option<bool> {
        self.0["pendingBackgroundTasks"]
            .as_array()
            .map(|tasks| !tasks.is_empty())
    }

    pub(crate) fn has_active_turn(&self) -> bool {
        let row = self.0;
        !row["activeRunId"].is_null()
            || !row["pendingRuntimeRequest"].is_null()
            || matches!(
                row["status"].as_str(),
                Some("pending" | "preparing" | "queued" | "starting" | "running" | "waiting")
            )
    }

    pub(crate) fn turn_activity(&self) -> RowChildren {
        let row = self.0;
        if self.has_active_turn() {
            RowChildren::Active
        } else if row.get("activeRunId").is_some_and(Value::is_null)
            && row.get("pendingRuntimeRequest").is_some_and(Value::is_null)
            && matches!(
                row["status"].as_str(),
                Some("idle" | "completed" | "failed" | "interrupted" | "cancelled" | "rolled_back")
            )
        {
            RowChildren::Quiet
        } else {
            RowChildren::Unknown
        }
    }

    /// What a role thread's row still carries after its run ended.
    pub(crate) fn leftover(&self) -> Option<Leftover> {
        let row = self.0;
        let ended = row.get("activeRunId").is_some_and(Value::is_null)
            && matches!(
                row["status"].as_str(),
                Some("completed" | "failed" | "interrupted" | "cancelled" | "rolled_back")
            );
        let request = !row["pendingRuntimeRequest"].is_null();
        let background = self.background() == Some(true);
        (ended && (request || background)).then_some(Leftover {
            request,
            background,
        })
    }

    /// The run a recorded stop was keyed to.
    pub(crate) fn run(&self) -> &str {
        self.0["latestRunId"].as_str().unwrap_or_default()
    }

    pub(crate) fn activity(&self) -> RowChildren {
        match (self.turn_activity(), self.background()) {
            (RowChildren::Active, _) | (_, Some(true)) => RowChildren::Active,
            (RowChildren::Quiet, Some(false)) => RowChildren::Quiet,
            _ => RowChildren::Unknown,
        }
    }
}

pub(crate) struct ThreadSnapshots {
    rows: BTreeMap<String, Arc<Value>>,
    row_revisions: BTreeMap<String, u64>,
    removals: BTreeMap<String, u64>,
    child_removals: BTreeMap<String, u64>,
    initial_revision: Option<u64>,
    projects: BTreeMap<String, Value>,
    sequence: Option<u64>,
    held: BTreeMap<String, Held>,
    reads: u64,
}

pub(crate) struct ShellDelta<'a> {
    sequence: u64,
    change: ShellChange<'a>,
}

enum ShellChange<'a> {
    ThreadUpdated {
        id: &'a str,
        row: &'a Value,
    },
    ThreadRemoved {
        id: &'a str,
        location: ShellLocation,
    },
    ProjectUpdated {
        id: &'a str,
        row: &'a Value,
    },
    ProjectRemoved {
        id: &'a str,
    },
}

#[derive(PartialEq, Eq)]
enum ShellLocation {
    Active,
    Archive,
}

impl ShellLocation {
    fn read(item: &Value) -> Result<Self, HostError> {
        match item["location"].as_str() {
            Some("active") => Ok(Self::Active),
            Some("archive") => Ok(Self::Archive),
            _ => Err(HostError::Protocol),
        }
    }
}

impl<'a> ShellDelta<'a> {
    pub(crate) fn read(item: &'a Value) -> Result<Self, HostError> {
        fn id(value: &Value) -> Result<&str, HostError> {
            value
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or(HostError::Protocol)
        }

        let sequence = item["sequence"].as_u64().ok_or(HostError::Protocol)?;
        let change = match item["kind"].as_str() {
            Some("thread.updated") => {
                ShellLocation::read(item)?;
                let row = &item["thread"];
                ShellChange::ThreadUpdated {
                    id: id(&row["id"])?,
                    row,
                }
            }
            Some("thread.removed") => ShellChange::ThreadRemoved {
                id: id(&item["threadId"])?,
                location: ShellLocation::read(item)?,
            },
            Some("project.updated") => {
                let row = &item["project"];
                ShellChange::ProjectUpdated {
                    id: id(&row["id"])?,
                    row,
                }
            }
            Some("project.removed") => ShellChange::ProjectRemoved {
                id: id(&item["projectId"])?,
            },
            _ => return Err(HostError::Protocol),
        };
        Ok(Self { sequence, change })
    }
}

struct Held {
    reply: Value,
    used_at: u64,
    observed_at: Instant,
    active: bool,
    same_marker: bool,
}

impl Held {
    fn fresh(&self) -> bool {
        self.observed_at.elapsed() < RUN_BACKSTOP
    }

    fn usable_for_run(&self, message: &str) -> bool {
        // Preserve the held observation of a quiet thread, for example when
        // a queued send was fenced before it could reach T3.
        (self.same_marker && !self.active)
            || self.reply["projection"]["runs"]
                .as_array()
                .is_some_and(|runs| runs.iter().any(|run| run["userMessageId"] == message))
    }
}

pub(crate) fn row_activity(row: &Value) -> RowChildren {
    ShellCustody(row).activity()
}

impl T3 {
    /// Live shell rows that could reopen housekeeping for an engine checkout.
    /// Read one row for a delta, or the inventory on synchronization.
    #[must_use]
    pub fn open_archive_threads(
        &self,
        root: &Path,
        thread: Option<&str>,
    ) -> Option<Vec<(String, PathBuf)>> {
        let candidate = |(id, row): (&String, &Arc<Value>)| {
            let path = Path::new(row["worktreePath"].as_str()?);
            let name = path.file_name()?.to_str()?;
            let direct = path.parent().and_then(Path::parent) == Some(root)
                && row["branch"]
                    .as_str()
                    .is_some_and(|branch| branch.starts_with("ns-"));
            let shard = path
                .parent()
                .filter(|parent| parent.parent().and_then(Path::parent) == Some(root))
                .and_then(Path::file_name)
                .and_then(|parent| parent.to_str())
                .is_some_and(|parent| {
                    name.starts_with('s') && row["branch"] == format!("{parent}-{name}")
                });
            (!closed_row(row) && (direct || shard)).then(|| (id.clone(), path.to_owned()))
        };
        self.rpc.with_shell(|shell| {
            let rows = &shell?.rows;
            Some(match thread {
                Some(id) => rows
                    .get_key_value(id)
                    .and_then(candidate)
                    .into_iter()
                    .collect(),
                None => rows.iter().filter_map(candidate).collect(),
            })
        })
    }

    /// Settlement requires a synchronized shell with every bound role closed or absent.
    #[must_use]
    pub fn archive_threads_closed(
        &self,
        threads: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> bool {
        self.rpc.with_shell(|shell| {
            shell.is_some_and(|shell| {
                threads.into_iter().all(|thread| {
                    shell
                        .rows
                        .get(thread.as_ref())
                        .is_none_or(|row| closed_row(row))
                })
            })
        })
    }
}

impl ThreadSnapshots {
    pub(crate) fn read(shell: &Value) -> Option<Self> {
        let snapshot = &shell["snapshot"];
        let mut rows = BTreeMap::new();
        for row in snapshot["threads"]
            .as_array()?
            .iter()
            .chain(snapshot["archivedThreads"].as_array().into_iter().flatten())
        {
            if rows
                .insert(row["id"].as_str()?.to_owned(), Arc::new(row.clone()))
                .is_some()
            {
                return None;
            }
        }
        let mut projects = BTreeMap::new();
        for project in snapshot["projects"].as_array()? {
            if projects
                .insert(project["id"].as_str()?.to_owned(), project.clone())
                .is_some()
            {
                return None;
            }
        }
        let sequence = snapshot["snapshotSequence"]
            .as_u64()
            .or_else(|| shell["snapshotSequence"].as_u64());
        Some(Self {
            rows,
            row_revisions: BTreeMap::new(),
            removals: BTreeMap::new(),
            child_removals: BTreeMap::new(),
            initial_revision: sequence,
            projects,
            sequence,
            held: BTreeMap::new(),
            reads: 0,
        })
    }

    pub(crate) fn update(&mut self, delta: ShellDelta<'_>, inbox: Option<&str>) -> bool {
        let ShellDelta { sequence, change } = delta;
        if self.sequence.is_some_and(|prior| sequence < prior) {
            return false;
        }
        self.sequence = Some(sequence);
        match change {
            ShellChange::ThreadUpdated { id, row } => {
                let prior = self.rows.get(id);
                if prior.is_some_and(|prior| **prior == *row) {
                    return inbox != Some(id);
                }
                if closed_row(row) && prior.is_none_or(|prior| !closed_row(prior)) {
                    let prior = prior.cloned();
                    self.record_removal(id, prior.as_deref().or(Some(row)), sequence);
                }
                self.row_revisions.insert(id.to_owned(), sequence);
                self.held.remove(id);
                self.rows.insert(id.to_owned(), Arc::new(row.clone()));
            }
            ShellChange::ThreadRemoved { id, location } => {
                if let Some(row) = self.rows.get(id)
                    && (location == ShellLocation::Archive) == row["archivedAt"].is_null()
                {
                    // A move can leave the thread listed in the other location.
                    return false;
                }
                let row = self.rows.remove(id);
                self.record_removal(id, row.as_deref(), sequence);
                self.held.remove(id);
                self.row_revisions.remove(id);
            }
            ShellChange::ProjectUpdated { id, row } => {
                self.projects.insert(id.to_owned(), row.clone());
            }
            ShellChange::ProjectRemoved { id } => {
                self.projects.remove(id);
            }
        }
        true
    }

    fn record_removal(&mut self, id: &str, row: Option<&Value>, sequence: u64) {
        self.removals
            .entry(id.to_owned())
            .and_modify(|prior| *prior = (*prior).max(sequence))
            .or_insert(sequence);
        if let Some(row) = row {
            for parent in [
                row["parentThreadId"].as_str(),
                row["lineage"]["parentThreadId"].as_str(),
                row["lineage"]["rootThreadId"].as_str(),
            ]
            .into_iter()
            .flatten()
            {
                if parent != id {
                    self.child_removals
                        .entry(parent.to_owned())
                        .and_modify(|prior| *prior = (*prior).max(sequence))
                        .or_insert(sequence);
                }
            }
        }
    }

    pub(crate) fn removed_since(&self, parent: &str, threads: &[String], sequence: u64) -> bool {
        self.child_removals
            .get(parent)
            .is_some_and(|&removed| removed > sequence)
            || threads
                .iter()
                .any(|id| self.thread_removed_since(id, sequence))
    }

    pub(crate) fn thread_removed_since(&self, id: &str, sequence: u64) -> bool {
        self.removals
            .get(id)
            .is_some_and(|&removed| removed > sequence)
    }

    pub(crate) fn forget(&mut self, id: &str) {
        self.held.remove(id);
    }

    pub(crate) const fn revision(&self) -> Option<u64> {
        self.sequence
    }

    pub(crate) fn row_revision(&self, id: &str) -> Option<(u64, bool)> {
        self.row_revisions
            .get(id)
            .map(|&revision| (revision, false))
            .or_else(|| self.initial_revision.map(|revision| (revision, true)))
    }

    pub(crate) fn marker(&self, id: &str) -> Option<Arc<Value>> {
        self.rows.get(id).cloned()
    }

    pub(crate) fn children(&self, parent: &str) -> impl Iterator<Item = &str> {
        self.rows.iter().filter_map(move |(id, row)| {
            (row["deletedAt"].is_null() && belongs_to(row, parent)).then_some(id.as_str())
        })
    }

    pub(crate) fn row_children(&self, parent: &str, roles: &[&str]) -> (RowChildren, u64) {
        roles
            .iter()
            .copied()
            .chain(self.children(parent))
            .filter_map(|id| self.rows.get(id))
            .fold((RowChildren::Quiet, 0), |(activity, latest), row| {
                let ended = row["latestRunCompletedAt"]
                    .as_str()
                    .and_then(|at| crate::task_row::timestamp_ms(at).ok())
                    .unwrap_or(0);
                let child = if closed_row(row) {
                    RowChildren::Quiet
                } else {
                    match ShellCustody(row).activity() {
                        RowChildren::Unknown
                            if row["status"].is_string()
                                && row.get("activeRunId").is_some_and(Value::is_null) =>
                        {
                            RowChildren::Quiet
                        }
                        activity => activity,
                    }
                };
                (activity.max(child), latest.max(ended))
            })
    }

    pub(crate) fn project(&self, id: &str) -> Option<RegisteredProject> {
        RegisteredProject::read(self.projects.get(id)?)
    }

    /// Match a `owner/name` GitHub origin at its exact checkout root.
    pub(crate) fn repository_project(&self, origin: &str, root: &Path) -> RepositoryProject {
        let key = format!("github.com/{origin}");
        let mut unidentified = false;
        for (id, row) in &self.projects {
            let Some(project) =
                RegisteredProject::read(row).filter(|project| Path::new(&project.root) == root)
            else {
                continue;
            };
            match &project.origin_key {
                Some(found) if found.eq_ignore_ascii_case(&key) => {
                    return RepositoryProject::Found(id.clone(), project);
                }
                Some(_) => {}
                None => unidentified = true,
            }
        }
        if unidentified {
            RepositoryProject::Unidentified
        } else {
            RepositoryProject::Missing
        }
    }

    pub(crate) fn title_threads(&self, provider: &str) -> Vec<String> {
        self.rows
            .iter()
            .filter(|(_, row)| {
                !closed_row(row)
                    && row["providerInstanceId"] == provider
                    && row["projectId"]
                        .as_str()
                        .is_some_and(|id| self.project(id).is_some())
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(crate) fn snapshot(&self) -> Value {
        let threads: Vec<_> = self
            .rows
            .values()
            .map(AsRef::as_ref)
            .filter(|row| row["deletedAt"].is_null() && row["archivedAt"].is_null())
            .collect();
        let projects: Vec<_> = self.projects.values().collect();
        json!({"snapshot": {"threads": threads, "projects": projects}})
    }

    pub(crate) fn delivery_cleared_snooze(
        &self,
        thread: &str,
        message: &str,
        snoozed_at: Option<u64>,
    ) -> bool {
        let Some(held) = self.held.get(thread).filter(|held| held.same_marker) else {
            return false;
        };
        let projection = &held.reply["projection"];
        let row = &projection["thread"];
        if !row["snoozedUntil"].is_null()
            || snoozed_at
                .zip(
                    row["lastSnoozeWakeAt"]
                        .as_str()
                        .and_then(|at| crate::task_row::timestamp_ms(at).ok()),
                )
                .is_some_and(|(snoozed, woke)| woke > snoozed)
        {
            return false;
        }
        [("messages", "id"), ("runs", "userMessageId")]
            .into_iter()
            .any(|(collection, key)| {
                projection[collection]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item[key] == message))
            })
    }

    pub(crate) fn get(
        &mut self,
        id: &str,
        policy: ThreadRead<'_>,
        requested_at: Instant,
    ) -> Option<Value> {
        let held = self.held.get_mut(id)?;
        // Admission serializes native calls. Readers already waiting can share
        // the result even when it is too volatile for a later observation.
        let fresh = held.fresh();
        let overlapping = fresh && requested_at < held.observed_at;
        let reusable = match policy {
            ThreadRead::Exact | ThreadRead::Stop => false,
            ThreadRead::Inbox => held.same_marker || overlapping,
            ThreadRead::Observation => (held.same_marker && !held.active) || overlapping,
            ThreadRead::SentRun(message) => (fresh && held.usable_for_run(message)) || overlapping,
        };
        if !reusable {
            return None;
        }
        self.reads += 1;
        held.used_at = self.reads;
        Some(held.reply.clone())
    }

    pub(crate) fn keep(&mut self, id: &str, marker: &Value, reply: &Value, ahead: bool) {
        let same_marker = marker["updatedAt"].as_str().is_none_or(|updated| {
            reply
                .pointer("/projection/thread/updatedAt")
                .and_then(Value::as_str)
                == Some(updated)
        });
        if reply
            .pointer("/projection/thread/id")
            .and_then(Value::as_str)
            != Some(id)
            || (!same_marker && !ahead)
            || reply.to_string().len() > MAX_SNAPSHOT_BYTES
        {
            self.forget(id);
            return;
        }
        if self.held.len() == MAX_SNAPSHOTS
            && !self.held.contains_key(id)
            && let Some(oldest) = self
                .held
                .iter()
                .min_by_key(|(_, held)| held.used_at)
                .map(|(id, _)| id.clone())
        {
            self.held.remove(&oldest);
        }
        self.reads += 1;
        self.held.insert(
            id.to_owned(),
            Held {
                reply: reply.clone(),
                used_at: self.reads,
                observed_at: Instant::now(),
                active: row_activity(marker) == RowChildren::Active,
                same_marker,
            },
        );
    }
}

pub(crate) fn belongs_to(row: &Value, parent: &str) -> bool {
    row["parentThreadId"] == parent
        || row["lineage"]["parentThreadId"] == parent
        || (row["id"] != parent && row["lineage"]["rootThreadId"] == parent)
}
