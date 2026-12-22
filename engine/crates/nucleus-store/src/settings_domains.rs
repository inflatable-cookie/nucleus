use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    path::PathBuf,
};

use longhorn_config::{DomainIssue, StorageClass};
use nucleus_core::profiles::{Effort, Profile, Provider, Slots, UsageLevel};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::{Host, Url};

use crate::settings::SettingsValue;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamedProfile {
    pub name: String,
    pub selection: Profile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default = "enabled_by_default", skip_serializing_if = "enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub feature_values: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unrated: bool,
}

const fn enabled_by_default() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde passes fields by reference"
)]
const fn enabled(value: &bool) -> bool {
    *value
}

/// Why the operator paused a subscription group, and when they expect it back.
/// Settings keeps it beside the pause so a timed pause lifts at its retry time
/// instead of staying until the operator resumes the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PauseDetail {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Profiles {
    pub profiles: Vec<NamedProfile>,
    #[serde(default)]
    pub paused_groups: BTreeSet<String>,
    /// A paused group's operator detail. A detail never pauses a group by
    /// itself, and one left behind by a pause the operator already resumed is
    /// ignored.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pause_details: BTreeMap<String, PauseDetail>,
}

impl SettingsValue for Profiles {
    const ID: &'static str = "nucleus.engine.profiles";
    const FILE: &'static str = "profiles.json";
    const CLASS: StorageClass = StorageClass::UserConfig;

    fn validate(&self) -> Result<(), DomainIssue> {
        let mut ids = std::collections::BTreeSet::new();
        for (index, profile) in self.profiles.iter().enumerate() {
            check(
                key(&profile.selection.id),
                "profiles.selection.id",
                &format!(
                    "profiles[{index}].selection.id must be a non-empty key without control characters"
                ),
            )?;
            check(
                ids.insert(&profile.selection.id),
                "profiles.selection.id",
                &format!("profiles[{index}].selection.id duplicates an existing profile ID"),
            )?;
            check(
                text(&profile.name),
                "profiles.name",
                &format!(
                    "profiles[{index}].name must be nonempty and at most 240 characters without control characters"
                ),
            )?;
            check(
                profile.selection.model.is_empty() || text(&profile.selection.model),
                "profiles.selection.model",
                &format!(
                    "profiles[{index}].selection.model must be at most 240 characters without control characters"
                ),
            )?;
            check(
                profile
                    .group
                    .as_ref()
                    .is_none_or(|group| text(group) && group.trim() == group),
                "profiles.group",
                &format!("profiles[{index}].group must be nonempty and trimmed"),
            )?;
        }
        for (index, group) in self.paused_groups.iter().enumerate() {
            check(
                text(group) && group.trim() == group,
                "pausedGroups",
                &format!("pausedGroups[{index}] must be nonempty and trimmed"),
            )?;
        }
        for (group, detail) in &self.pause_details {
            check(
                text(group) && group.trim() == group,
                "pauseDetails",
                &format!("pauseDetails[{group:?}]: group name must be nonempty and trimmed"),
            )?;
            check(
                text(&detail.reason),
                "pauseDetails.reason",
                &format!(
                    "pauseDetails[{group:?}].reason must be nonempty and at most 240 characters without control characters"
                ),
            )?;
            check(
                detail.retry_at_ms.is_none_or(|retry| retry > 0),
                "pauseDetails.retryAtMs",
                &format!("pauseDetails[{group:?}].retryAtMs must be positive"),
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DispatchSettings {
    pub usage: UsageLevel,
    pub usage_until_ms: Option<u64>,
    pub heavy_slots: u32,
    pub total_slots: u32,
    #[serde(default = "default_project_slots")]
    pub project_default_slots: u32,
    #[serde(default)]
    pub project_slot_overrides: BTreeMap<String, u32>,
    #[serde(default = "default_thread_retention_days")]
    pub thread_retention_days: u32,
    #[serde(default = "default_thread_retention_interval_hours")]
    pub thread_retention_interval_hours: u32,
    #[serde(default)]
    pub mode: DispatchMode,
    /// Starts a planner in a T3 project that has no default model.
    #[serde(default)]
    pub planner_model: PlannerModel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlannerModel {
    pub provider: Provider,
    pub model: String,
    #[serde(default)]
    pub effort: Option<Effort>,
}

impl Default for PlannerModel {
    fn default() -> Self {
        Self {
            provider: Provider::Claude,
            model: "claude-opus-5-5".into(),
            effort: Some(Effort::High),
        }
    }
}

/// The operator's global dispatch switch. It gates launches only; a stored
/// task never changes because of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchMode {
    /// Launch as usual.
    #[default]
    Running,
    /// Start no task that has never launched. Started tasks keep going.
    Held,
    /// Start no run. Running turns finish.
    Paused,
    /// Start no run and stop running turns. Running again relaunches them.
    Stopped,
}

impl DispatchMode {
    /// Whether this mode lets a task start its next run.
    #[must_use]
    pub const fn allows_launch(self, first_launch: bool) -> bool {
        match self {
            Self::Running => true,
            Self::Held => !first_launch,
            Self::Paused | Self::Stopped => false,
        }
    }
}

const fn default_project_slots() -> u32 {
    5
}

const fn default_thread_retention_days() -> u32 {
    3
}

const fn default_thread_retention_interval_hours() -> u32 {
    12
}

impl Default for DispatchSettings {
    fn default() -> Self {
        Self {
            usage: UsageLevel::Normal,
            usage_until_ms: None,
            heavy_slots: 5,
            total_slots: 32,
            project_default_slots: default_project_slots(),
            project_slot_overrides: BTreeMap::new(),
            thread_retention_days: default_thread_retention_days(),
            thread_retention_interval_hours: default_thread_retention_interval_hours(),
            mode: DispatchMode::Running,
            planner_model: PlannerModel::default(),
        }
    }
}

impl DispatchSettings {
    /// The heavy and total slot limits.
    #[must_use]
    pub const fn slots(&self) -> Slots {
        Slots {
            heavy: self.heavy_slots,
            total: self.total_slots,
        }
    }

    /// Resolve the limit in force for a registered project.
    #[must_use]
    pub fn project_slots(&self, project_key: &str) -> u32 {
        self.project_slot_overrides
            .get(project_key)
            .copied()
            .unwrap_or(self.project_default_slots)
    }

    #[must_use]
    pub fn effective_usage(&self, now_ms: u64) -> UsageLevel {
        match self.usage_until_ms {
            Some(end) if end <= now_ms => UsageLevel::Normal,
            _ => self.usage,
        }
    }
}

impl SettingsValue for DispatchSettings {
    const ID: &'static str = "nucleus.engine.dispatch";
    const FILE: &'static str = "dispatch.json";
    const CLASS: StorageClass = StorageClass::UserConfig;
    const VERSION: u32 = 4;

    fn validate(&self) -> Result<(), DomainIssue> {
        check(
            self.total_slots > 0,
            "totalSlots",
            "totalSlots must be at least 1",
        )?;
        check(
            self.heavy_slots <= self.total_slots,
            "heavySlots",
            "heavy slots cannot exceed total slots",
        )?;
        check(
            text(&self.planner_model.model),
            "plannerModel.model",
            "plannerModel.model must be nonempty and valid",
        )?;
        check(
            (1..=32).contains(&self.project_default_slots),
            "projectDefaultSlots",
            "projectDefaultSlots must be between 1 and 32",
        )?;
        for (id, &slots) in &self.project_slot_overrides {
            check(
                key(id),
                "projectSlotOverrides",
                &format!("projectSlotOverrides[{id:?}]: project ID must be a valid key"),
            )?;
            check(
                slots <= 64,
                "projectSlotOverrides",
                &format!("projectSlotOverrides[{id:?}] must be between 0 and 64"),
            )?;
        }
        check(
            (1..=90).contains(&self.thread_retention_days),
            "threadRetentionDays",
            "threadRetentionDays must be between 1 and 90",
        )?;
        check(
            (1..=168).contains(&self.thread_retention_interval_hours),
            "threadRetentionIntervalHours",
            "threadRetentionIntervalHours must be between 1 and 168",
        )?;
        check(
            self.usage_until_ms != Some(0),
            "usageUntilMs",
            "usageUntilMs must be positive",
        )?;
        check(
            self.usage_until_ms.is_none()
                || matches!(
                    self.usage,
                    UsageLevel::High | UsageLevel::ExtraHigh | UsageLevel::Maximum
                ),
            "usageUntilMs",
            "usageUntilMs is only allowed when usage is High, Extra high or Maximum",
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySettings {
    /// Canonical GitHub repository identity, such as `owner/repo`.
    pub origin: String,
    pub path: PathBuf,
    pub base: String,
    /// T3 project registered at this repository's exact checkout root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_project_title: Option<String>,
    /// Exact T3 callers enrolled for this route.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planner_threads: Vec<String>,
}

/// Where a project's run test temp is allocated (nucleus#1910). `ram` asks
/// Barge for the RAM volume first; `scratch` allocates from the scratch drive
/// alone, for a suite whose temp does not fit or run in RAM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TestTempPlacement {
    #[default]
    Ram,
    Scratch,
}

impl TestTempPlacement {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if takes the value by reference"
    )]
    fn is_ram(&self) -> bool {
        *self == Self::Ram
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner_claim: Option<PlannerClaim>,
    /// Threads that have held this project's planner claim, including cleared claims.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claimed_planner_threads: Vec<String>,
    pub name: String,
    #[serde(default)]
    pub archived: bool,
    /// `project_events.sequence` for the current archived state; absent before correlation or when active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_event: Option<i64>,
    #[serde(default)]
    pub repositories: Vec<RepositorySettings>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_up_to_date_base: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_merge_check: Option<String>,
    /// RAM is the default, so a row written before the setting stays unchanged.
    #[serde(default, skip_serializing_if = "TestTempPlacement::is_ram")]
    pub test_temp: TestTempPlacement,
    /// Opt-in reused checkout folder names (`<repo>-01`, `-02`, ...) for new ordinary tasks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reuse_checkout_folders: bool,
}

impl ProjectSettings {
    /// Record a new planner claim while keeping every current and replaced thread in claim history.
    pub fn set_planner_claim(&mut self, thread: String, occurrence: String) {
        if self
            .planner_claim
            .as_ref()
            .is_none_or(|claim| claim.thread != thread)
        {
            let previous = self.planner_claim.take();
            if let Some(previous) = &previous {
                for known in [Some(previous.thread.as_str()), previous.replaced.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    if !self
                        .claimed_planner_threads
                        .iter()
                        .any(|entry| entry == known)
                    {
                        self.claimed_planner_threads.push(known.to_owned());
                    }
                }
            }
            if !self
                .claimed_planner_threads
                .iter()
                .any(|entry| entry == &thread)
            {
                self.claimed_planner_threads.push(thread.clone());
            }
            self.planner_claim = Some(PlannerClaim {
                thread,
                occurrence,
                replaced: previous.map(|claim| claim.thread),
            });
        }
    }
}

/// A project message preference. The occurrence lets a restart finish its replacement notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlannerClaim {
    pub thread: String,
    pub occurrence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Projects {
    pub projects: BTreeMap<String, ProjectSettings>,
    /// Durable removals by project ID, including the repositories they retired.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub removed: BTreeMap<String, RemovedProject>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemovedProject {
    pub repositories: Vec<RemovedRepository>,
    /// Origins still barred from first-contact enrollment. The receipt stays immutable.
    pub blocked_origins: BTreeSet<String>,
    pub cleanup_pending: bool,
    pub digest: String,
    pub reason: String,
    pub removed_at_ms: u64,
    /// Verified planner thread that confirmed a delegated removal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovedRepository {
    pub origin: String,
    pub path: PathBuf,
}

impl Projects {
    /// Whether an ID has the form accepted by the project registry.
    #[must_use]
    pub fn valid_id(id: &str) -> bool {
        key(id)
    }

    #[must_use]
    pub fn removed_origin(&self, origin: &str) -> bool {
        let origin = origin.to_ascii_lowercase();
        self.removed
            .values()
            .any(|project| project.blocked_origins.contains(&origin))
    }

    /// Release an explicitly registered origin from the first-contact fence.
    ///
    /// # Errors
    /// Returns a conflict if the previous project's planning cleanup is pending.
    pub fn restore_origin(&mut self, origin: &str) -> Result<(), crate::StorageError> {
        let origin = origin.to_ascii_lowercase();
        for removed in self.removed.values_mut() {
            if removed.blocked_origins.contains(&origin) && removed.cleanup_pending {
                return Err(crate::StorageError::SettingsConflict);
            }
            removed.blocked_origins.remove(&origin);
        }
        Ok(())
    }

    #[must_use]
    pub fn has_pending_removals(&self) -> bool {
        self.removed.values().any(|removed| removed.cleanup_pending)
    }
}

impl SettingsValue for Projects {
    const ID: &'static str = "nucleus.engine.projects";
    const FILE: &'static str = "projects.json";
    // This registry belongs to the engine profile. It spans repository roots
    // so a reassignment can commit as one write.
    const CLASS: StorageClass = StorageClass::MachineState;

    fn validate(&self) -> Result<(), DomainIssue> {
        let mut origins = std::collections::BTreeSet::new();
        let mut host_projects = std::collections::BTreeSet::new();
        let mut planners = std::collections::BTreeSet::new();
        for (id, project) in &self.projects {
            self.validate_project(id, project, &mut origins, &mut host_projects, &mut planners)?;
        }
        Ok(())
    }
}

impl Projects {
    fn validate_project<'a>(
        &self,
        id: &str,
        project: &'a ProjectSettings,
        origins: &mut BTreeSet<String>,
        host_projects: &mut BTreeSet<&'a str>,
        planners: &mut BTreeSet<&'a str>,
    ) -> Result<(), DomainIssue> {
        check(
            Self::valid_id(id),
            "projects",
            &format!("projects[{id:?}]: project ID must be a valid key"),
        )?;
        check(
            text(&project.name),
            "projects.name",
            &format!(
                "projects[{id:?}].name must be nonempty and at most 240 characters without control characters"
            ),
        )?;
        for (index, thread) in project.claimed_planner_threads.iter().enumerate() {
            check(
                text(thread) && thread.trim() == thread,
                "projects.claimedPlannerThreads",
                &format!(
                    "projects[{id:?}].claimedPlannerThreads[{index}] must be nonempty and trimmed"
                ),
            )?;
        }
        check(
            self.removed
                .get(id)
                .is_none_or(|removed| !removed.cleanup_pending),
            "projects",
            &format!("projects[{id:?}] still has pending removal cleanup"),
        )?;
        check(
            project
                .archive_event
                .is_none_or(|sequence| project.archived && sequence > 0),
            "projects.archiveEvent",
            &format!(
                "projects[{id:?}].archiveEvent requires archived to be true and a positive sequence"
            ),
        )?;
        check(
            project.pre_merge_check.as_deref().is_none_or(|cmd| {
                !cmd.is_empty()
                    && cmd.trim() == cmd
                    && cmd.len() <= 1000
                    && !cmd.chars().any(char::is_control)
            }),
            "projects.preMergeCheck",
            &format!("projects[{id:?}].preMergeCheck must be a single non-empty line"),
        )?;
        for (index, repo) in project.repositories.iter().enumerate() {
            self.validate_repository(id, index, repo, origins, host_projects, planners)?;
        }
        Ok(())
    }

    fn validate_repository<'a>(
        &self,
        id: &str,
        index: usize,
        repo: &'a RepositorySettings,
        origins: &mut BTreeSet<String>,
        host_projects: &mut BTreeSet<&'a str>,
        planners: &mut BTreeSet<&'a str>,
    ) -> Result<(), DomainIssue> {
        check(
            repo.origin
                .split_once('/')
                .is_some_and(|(owner, name)| key(owner) && key(name)),
            "projects.repositories.origin",
            &format!(
                "projects[{id:?}].repositories[{index}].origin must use the owner/repo format"
            ),
        )?;
        check(
            !self.removed_origin(&repo.origin),
            "projects.repositories.origin",
            &format!(
                "projects[{id:?}].repositories[{index}].origin is blocked by a previous removal"
            ),
        )?;
        check(
            origins.insert(repo.origin.to_ascii_lowercase()),
            "projects.repositories.origin",
            &format!(
                "projects[{id:?}].repositories[{index}].origin is already assigned to a project"
            ),
        )?;
        check(
            absolute_path(&repo.path),
            "projects.repositories.path",
            &format!(
                "projects[{id:?}].repositories[{index}].path must be an absolute path without parent segments"
            ),
        )?;
        check(
            branch(&repo.base),
            "projects.repositories.base",
            &format!("projects[{id:?}].repositories[{index}].base must be a valid branch name"),
        )?;
        if let Some(host_project) = repo.host_project.as_deref() {
            check(
                text(host_project) && host_project.trim() == host_project,
                "projects.repositories.hostProject",
                &format!(
                    "projects[{id:?}].repositories[{index}].hostProject must be nonempty and trimmed"
                ),
            )?;
            check(
                host_projects.insert(host_project),
                "projects.repositories.hostProject",
                &format!(
                    "projects[{id:?}].repositories[{index}].hostProject is already bound to another repository"
                ),
            )?;
        }
        for (thread_index, thread) in repo.planner_threads.iter().enumerate() {
            check(
                repo.host_project.is_some(),
                "projects.repositories.plannerThreads",
                &format!(
                    "projects[{id:?}].repositories[{index}].plannerThreads requires hostProject to be set"
                ),
            )?;
            check(
                text(thread) && thread.trim() == thread,
                "projects.repositories.plannerThreads",
                &format!(
                    "projects[{id:?}].repositories[{index}].plannerThreads[{thread_index}] must be nonempty and trimmed"
                ),
            )?;
            check(
                planners.insert(thread.as_str()),
                "projects.repositories.plannerThreads",
                &format!(
                    "projects[{id:?}].repositories[{index}].plannerThreads[{thread_index}] is already bound to another repository"
                ),
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct T3Settings {
    pub endpoint: Url,
    /// An environment key identifying a credential supplied by the launcher.
    pub credential_ref: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Hosts {
    pub t3: Option<T3Settings>,
}

impl SettingsValue for Hosts {
    const ID: &'static str = "nucleus.engine.hosts";
    const FILE: &'static str = "hosts.json";
    const CLASS: StorageClass = StorageClass::MachineState;

    fn validate(&self) -> Result<(), DomainIssue> {
        if let Some(t3) = &self.t3 {
            let endpoint = &t3.endpoint;
            let loopback = match endpoint.host() {
                Some(Host::Domain(host)) => host == "localhost",
                Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
                Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
                None => false,
            };
            check(
                matches!(endpoint.scheme(), "http" | "https")
                    && loopback
                    && endpoint.username().is_empty()
                    && endpoint.password().is_none()
                    && endpoint.path() == "/"
                    && endpoint.query().is_none()
                    && endpoint.fragment().is_none(),
                "t3.endpoint",
                "t3.endpoint must be a loopback HTTP endpoint without credentials, a path or a query",
            )?;
            let reference = t3.credential_ref.as_bytes();
            check(
                reference.len() <= 128
                    && reference.first().is_some_and(u8::is_ascii_uppercase)
                    && reference
                        .iter()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_'),
                "t3.credentialRef",
                "t3.credentialRef must be an uppercase ASCII environment variable name (up to 128 characters)",
            )?;
        }
        Ok(())
    }
}

fn absolute_path(path: &std::path::Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|path| !path.chars().any(char::is_control))
        && path
            .components()
            .all(|part| !matches!(part, std::path::Component::ParentDir))
}

fn branch(value: &str) -> bool {
    text(value)
        && value != "@"
        && !value.starts_with('-')
        && !value.ends_with('.')
        && !value.contains("..")
        && !value.contains("@{")
        && !value.contains([' ', '~', '^', ':', '?', '*', '[', '\\'])
        && value.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .rsplit_once('.')
                    .is_none_or(|(_, suffix)| suffix != "lock")
        })
}

fn key(value: &str) -> bool {
    crate::bounded_key(value, 240)
}

fn text(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 240 && !value.chars().any(char::is_control)
}

pub(super) fn check(test: bool, code: &str, message: &str) -> Result<(), DomainIssue> {
    if test {
        Ok(())
    } else {
        Err(DomainIssue::new(code, message))
    }
}

#[cfg(test)]
mod dispatch_mode_tests {
    use super::{DispatchMode, DispatchSettings};

    #[test]
    fn dispatch_mode_gates_first_launches_and_every_launch() {
        assert!(DispatchMode::Running.allows_launch(true));
        assert!(!DispatchMode::Held.allows_launch(true));
        assert!(DispatchMode::Held.allows_launch(false));
        for mode in [DispatchMode::Paused, DispatchMode::Stopped] {
            assert!(!mode.allows_launch(true) && !mode.allows_launch(false));
        }
    }

    #[test]
    fn a_saved_domain_without_a_mode_reads_as_running() {
        let saved: DispatchSettings = serde_json::from_value(serde_json::json!({
            "usage": "normal", "usageUntilMs": null,
            "heavySlots": 1, "totalSlots": 2
        }))
        .expect("dispatch settings");
        assert_eq!(saved.mode, DispatchMode::Running);
        let stopped: DispatchSettings = serde_json::from_value(serde_json::json!({
            "usage": "normal", "usageUntilMs": null,
            "heavySlots": 1, "totalSlots": 2, "mode": "stopped"
        }))
        .expect("dispatch settings");
        assert_eq!(stopped.mode, DispatchMode::Stopped);
    }
}

#[cfg(test)]
mod pause_detail_tests {
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::json;

    use super::{PauseDetail, Profiles};
    use crate::settings::SettingsValue;

    fn paused(detail: PauseDetail) -> Profiles {
        Profiles {
            paused_groups: BTreeSet::from(["team".to_owned()]),
            pause_details: BTreeMap::from([("team".to_owned(), detail)]),
            ..Profiles::default()
        }
    }

    #[test]
    fn a_pause_detail_needs_a_trimmed_group_a_reason_and_a_positive_retry_time() {
        let timed = PauseDetail {
            reason: "Waiting for the plan to renew".into(),
            retry_at_ms: Some(1_800_000_000_000),
        };
        assert!(paused(timed.clone()).validate().is_ok());
        assert!(
            paused(PauseDetail {
                reason: "Resume by hand".into(),
                retry_at_ms: None,
            })
            .validate()
            .is_ok()
        );
        assert!(
            paused(PauseDetail {
                reason: " ".into(),
                retry_at_ms: None,
            })
            .validate()
            .is_err()
        );
        assert!(
            paused(PauseDetail {
                retry_at_ms: Some(0),
                ..timed
            })
            .validate()
            .is_err()
        );
    }

    #[test]
    fn a_pause_written_without_a_detail_keeps_the_stored_file_shape() {
        let profiles: Profiles = serde_json::from_value(json!({
            "profiles": [], "pausedGroups": ["team"]
        }))
        .expect("paused group names");
        assert_eq!(
            serde_json::to_value(&profiles).expect("stored value"),
            json!({"profiles": [], "pausedGroups": ["team"]})
        );
    }

    #[test]
    fn a_timed_pause_round_trips_its_reason_and_retry_time() {
        let value = json!({
            "profiles": [], "pausedGroups": ["team"],
            "pauseDetails": {"team": {"reason": "Waiting", "retryAtMs": 1_800_000_000_000_u64}}
        });
        let profiles: Profiles = serde_json::from_value(value.clone()).expect("pause detail");
        assert_eq!(
            serde_json::to_value(&profiles).expect("stored value"),
            value
        );
    }
}
