use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nucleus_core::{
    Action, Observation, Role, Run, Task, WaitReason,
    profiles::{
        BriefPolicy, Candidate, ExceptionSweep, LaunchPolicy, ProfileLaunch, ProfileLaunchError,
        RotationCounts, UsageLevel, decide_profile_launch, decide_sweep_launch,
        decide_weighted_launch, pending_complexity_reselection,
    },
};
use nucleus_hosts::{
    HostError, ProfileCatalog, ProfileOffer, ProviderLimit, RoleProfile, TaskHost,
    launch_provider_instance, snooze_deadline,
};
use nucleus_store::{DispatchMode, NamedProfile, Profiles, SubscriptionPause, TaskRow};

use crate::{Service, ServiceError, State, WaitDetail, now_ms};

#[cfg(test)]
pub(crate) mod tests;

/// The T3 runtime mode of a profile which names none.
const RUNTIME_MODE: &str = "full-access";

pub(super) struct SelectedLaunch {
    pub(super) intent: ProfileLaunch,
    pub(super) native: RoleProfile,
    pub(super) group: String,
    profiles: Arc<Profiles>,
    usage: UsageLevel,
}

pub(super) enum LaunchSelection {
    Profile(Box<SelectedLaunch>),
    Paused,
}

/// Why a subscription group cannot launch, kept with the group that paused.
#[derive(Clone)]
pub(super) enum GroupPause {
    Manual { group: String },
    Until { group: String, reset: u64 },
}

impl GroupPause {
    pub(super) fn remaining(&self, now: u64) -> bool {
        match self {
            Self::Manual { .. } => true,
            Self::Until { reset, .. } => *reset > now,
        }
    }

    pub(super) fn group(&self) -> &str {
        match self {
            Self::Manual { group } | Self::Until { group, .. } => group,
        }
    }

    fn reset(&self) -> Option<u64> {
        match self {
            Self::Manual { .. } => None,
            Self::Until { reset, .. } => Some(*reset),
        }
    }

    /// The task's wait cause: the paused group and when it resets.
    pub(super) fn cause(&self) -> String {
        match self.reset() {
            Some(reset) => format!(
                "Paused: subscription group {} resets at {}.",
                self.group(),
                snooze_deadline(reset)
            ),
            None => format!(
                "Paused: subscription group {}. Resume it in Profiles.",
                self.group()
            ),
        }
    }
}

impl SelectedLaunch {
    pub(super) fn is_current(&self, state: &State) -> bool {
        state
            .settings
            .profiles
            .as_ref()
            .is_some_and(|profiles| Arc::ptr_eq(profiles, &self.profiles))
            && usage(state) == self.usage
    }
}

impl Service {
    pub(super) async fn select_launch(
        &self,
        task: &Task,
        observation: &Observation,
        role: Role,
        host: &impl TaskHost,
    ) -> Result<LaunchSelection, ServiceError> {
        {
            let state = self.state.lock().await;
            let mode = state
                .settings
                .dispatch
                .as_ref()
                .map_or(DispatchMode::Running, |dispatch| dispatch.mode);
            if !mode.allows_launch(state.first_launch(task)?) {
                return Ok(LaunchSelection::Paused);
            }
            if state.settings.profiles.is_none() {
                return Err(ServiceError::ProfileConfiguration);
            }
        }
        let catalog = host.profile_catalog().await?;
        let mut state = self.state.lock().await;
        let sweep = if role == Role::Worker
            && let Some(shard) = state.store.batch_execution(&task.identity().id)?
            && shard.phase.wave_worker()
            && shard.sweep_started
        {
            let config = state
                .store
                .batch_config(&shard.task)?
                .ok_or(ServiceError::Missing)?;
            Some(
                serde_json::from_value(config.exception_sweep)
                    .map_err(nucleus_store::StoreError::from)?,
            )
        } else {
            None
        };
        select_profile(&mut state, task, observation, role, catalog, sweep.as_ref())
    }

    pub(super) fn effective_profile_groups<'a>(
        &self,
        profiles: &'a Profiles,
    ) -> BTreeMap<&'a str, String> {
        let catalog = self.host.cached_profile_catalog();
        profiles
            .profiles
            .iter()
            .filter_map(|profile| {
                let group = profile
                    .group
                    .as_deref()
                    .or(profile.provider_instance_id.as_deref())
                    .map(str::to_owned)
                    .or_else(|| {
                        profile_offer(catalog.as_deref()?, profile).map(|(_, group)| group)
                    })?;
                Some((profile.selection.id.as_str(), group))
            })
            .collect()
    }
}

fn profile_offer(
    catalog: &ProfileCatalog,
    profile: &NamedProfile,
) -> Option<(ProfileOffer, String)> {
    let offer = catalog.offer(
        &profile.selection,
        profile.provider_instance_id.as_deref(),
        profile.mode_id.as_deref().unwrap_or(RUNTIME_MODE),
        &profile.feature_values,
    )?;
    let group = profile
        .group
        .as_deref()
        .unwrap_or_else(|| offer.instance())
        .to_owned();
    Some((offer, group))
}

fn select_profile(
    state: &mut State,
    task: &Task,
    observation: &Observation,
    role: Role,
    catalog: &ProfileCatalog,
    sweep: Option<&ExceptionSweep>,
) -> Result<LaunchSelection, ServiceError> {
    let profiles = state
        .settings
        .profiles
        .as_ref()
        .ok_or(HostError::Configuration)?;
    let usage = usage(state);
    let now = now_ms();
    let resets = state.store.active_provider_pauses(now)?;
    let mut offers = Vec::new();
    for profile in &profiles.profiles {
        if !profile.enabled || profile.selection.model.is_empty() {
            continue;
        }
        let Some((offer, group)) = profile_offer(catalog, profile) else {
            continue;
        };
        let counts = state
            .store
            .rotation_counts(role, &profile.selection.id, &group);
        let efforts: Vec<_> = offer.efforts().collect();
        let pause = settings_pause(profiles, &group, now).or_else(|| {
            resets.get(&group).map(|&reset| GroupPause::Until {
                group: group.clone(),
                reset,
            })
        });
        offers.push((&profile.selection, offer, efforts, group, counts, pause));
    }
    let mut candidates: Vec<_> = offers
        .iter()
        .map(|(profile, _, efforts, _, counts, pause)| Candidate {
            profile,
            group_available: pause.is_none(),
            supported_efforts: efforts,
            counts: counts.unwrap_or_default(),
        })
        .collect();
    let fallback = offers
        .iter()
        .any(|(_, _, _, _, counts, _)| counts.is_none())
        || candidates
            .iter()
            .all(|candidate| candidate.counts == RotationCounts::default());
    let sample = if fallback {
        let mut sample = [0; 8];
        getrandom::fill(&mut sample).map_err(|_| ServiceError::Ticket)?;
        Some(u64::from_ne_bytes(sample))
    } else {
        None
    };
    let choose = |candidates: &[Candidate<'_>]| {
        let policy = LaunchPolicy { usage, candidates };
        if let Some(sweep) = sweep {
            return decide_sweep_launch(task, observation, &policy, sample, sweep);
        }
        sample.map_or_else(
            || decide_profile_launch(task, observation, &policy),
            |sample| decide_weighted_launch(task, observation, &policy, sample),
        )
    };
    let intent = match choose(&candidates) {
        Ok(Some(intent)) => intent,
        Ok(None) => return Err(ServiceError::Input),
        Err(
            error @ (ProfileLaunchError::NoEligibleProfile { .. }
            | ProfileLaunchError::RequiredProfileUnavailable { .. }),
        ) => {
            let pauses: Vec<_> = offers
                .iter()
                .map(|(_, _, _, _, _, pause)| pause.clone())
                .collect();
            let next_reset = earliest_eligible_pause(&mut candidates, &pauses, choose);
            let offered = |id: &str| offers.iter().any(|(profile, ..)| profile.id == id);
            let refusal = profile_refusal(error, profiles, usage, offered, next_reset.as_ref());
            if let Some((_, pause)) = next_reset {
                state.group_waits.insert(task.identity().id.clone(), pause);
            }
            return Err(refusal);
        }
        Err(error) => return Err(error.into()),
    };
    state.group_waits.remove(&task.identity().id);
    let (_, offer, _, group, _, _) = offers
        .iter()
        .find(|(profile, ..)| profile.id == intent.profile().id)
        .ok_or(HostError::Configuration)?;
    let native = offer.resolve(intent.profile().effort)?;
    Ok(LaunchSelection::Profile(Box::new(SelectedLaunch {
        intent,
        native,
        group: group.clone(),
        profiles: Arc::clone(profiles),
        usage,
    })))
}

fn profile_refusal(
    error: ProfileLaunchError,
    profiles: &Profiles,
    usage: UsageLevel,
    offered: impl Fn(&str) -> bool,
    paused: Option<&(String, GroupPause)>,
) -> ServiceError {
    let find = |id: &str| profiles.profiles.iter().find(|p| p.selection.id == id);
    let (reason, label, detail) = match error {
        ProfileLaunchError::RequiredProfileUnavailable { role, id } => {
            let profile = find(&id);
            let name = profile.map_or(id.as_str(), |p| p.name.as_str());
            let (status, cause) = match (profile, paused) {
                (None, _) => ("missing", "is missing from Profiles.".into()),
                (Some(p), _) if !p.enabled => ("disabled", "is disabled in Profiles.".into()),
                (_, Some((_, pause))) => ("paused", format!("can't start. {}", pause.cause())),
                (_, _) if !offered(&id) => (
                    "unavailable",
                    "has no matching model or runtime in the host.".into(),
                ),
                _ => (
                    "unavailable",
                    format!("doesn't meet the task's requirements at {usage:?} usage."),
                ),
            };
            (
                WaitReason::RequiredProfileUnavailable,
                format!("Profile {status} · {name}"),
                format!("Required {role:?} profile {name} ({id}) {cause}"),
            )
        }
        ProfileLaunchError::NoEligibleProfile { role, demand } => {
            let mut label = format!("No eligible profile · {usage:?} usage");
            let mut detail =
                format!("No eligible {role:?} profile for the {demand:?} tier at {usage:?} usage.");
            if let Some((id, pause)) = paused {
                let name = find(id).map_or(id.as_str(), |p| p.name.as_str());
                label = format!("Profile paused · {name}");
                detail = format!("{detail} {name} can't start. {}", pause.cause());
            } else if let [profile] = profiles.profiles.as_slice() {
                let name = &profile.name;
                let cause = if !profile.enabled {
                    "is disabled"
                } else if !offered(&profile.selection.id) {
                    "has no matching model or runtime in the host"
                } else {
                    "is outside the eligible pool"
                };
                detail = format!("{detail} {name} {cause}.");
            }
            (WaitReason::NoEligibleProfile, label, detail)
        }
        other => return other.into(),
    };
    ServiceError::ProfileRefused {
        reason,
        label,
        detail,
    }
}

pub(super) fn refusal(error: &ServiceError) -> Option<(WaitReason, WaitDetail)> {
    let (reason, label, detail) = match error {
        ServiceError::ProfileRefused {
            reason,
            label,
            detail,
        } => (*reason, label.clone(), detail.clone()),
        ServiceError::ProfileConfiguration => (
            WaitReason::NoEligibleProfile,
            "Profiles needed".into(),
            "Set up Profiles before this task can start.".into(),
        ),
        _ => return None,
    };
    Some((reason, WaitDetail::Profile { label, detail }))
}

impl Service {
    pub(super) async fn record_provider_limit(
        &self,
        row: &TaskRow,
        run: &Run,
        limit: &ProviderLimit,
    ) -> Result<(String, String, Option<u64>), ServiceError> {
        let state = self.state.lock().await;
        if self.lookup(&state, &row.task.identity().id)? != *row {
            return Err(nucleus_store::StoreError::StaleTask.into());
        }
        let expected = launch_provider_instance(run)?;
        let group = if expected.as_deref().is_none_or(|id| id == limit.instance) {
            state.launch_group(run, &limit.instance)
        } else {
            // A native provider switch cannot exhaust the originally selected subscription.
            &limit.instance
        };
        let requested = limit_pause(limit);
        let pause = self
            .save_subscription_pause(&state, group, requested, now_ms())?
            .unwrap_or(requested);
        let horizon = nucleus_hosts::snooze_deadline(pause.until_ms);
        let cause = if pause.fallback {
            format!(
                "Provider usage limit for subscription group {group}. Reset unknown, clear in Profiles after topping up. Automatic retry at {horizon}."
            )
        } else {
            format!("Provider usage limit for subscription group {group}. Reset at {horizon}.")
        };
        Ok((cause, group.to_owned(), limit.reset_at_ms))
    }

    pub(super) fn record_subscription_pause(
        &self,
        state: &State,
        group: &str,
        deadline: u64,
        now: u64,
    ) -> Result<Option<u64>, ServiceError> {
        Ok(self
            .save_subscription_pause(
                state,
                group,
                SubscriptionPause {
                    until_ms: deadline,
                    fallback: false,
                },
                now,
            )?
            .map(|pause| pause.until_ms))
    }

    fn save_subscription_pause(
        &self,
        state: &State,
        group: &str,
        pause: SubscriptionPause,
        now: u64,
    ) -> Result<Option<SubscriptionPause>, ServiceError> {
        if state.store.set_subscription_pause(group, pause, now)? {
            self.profile_usage_changes.send_replace(());
            return Ok(Some(pause));
        }
        Ok(state.store.subscription_pause(group, now)?)
    }

    pub(super) async fn pause_prepared(
        &self,
        row: &TaskRow,
        observation: &Observation,
    ) -> Result<Option<Action>, ServiceError> {
        let task = &row.task;
        let run = task.run().ok_or(ServiceError::Input)?;
        let mut state = self.state.lock().await;
        let Some(pause) = state.prepared_pause(run)? else {
            return Ok(None);
        };
        if run.last_send_at_ms().is_none() && !brief_requires_reserved_profile(task, run)? {
            let mut updated = task.clone();
            if updated.discard_paused_reservation(observation) {
                drop(state);
                let _fence = self.effect(row).await?;
                self.save(row, updated, &crate::event("paused_reservation_released"))
                    .await?;
                return Ok(Some(Action::Advance(task.phase())));
            }
        }
        state.group_waits.insert(task.identity().id.clone(), pause);
        Ok(Some(Action::Wait(WaitReason::ProfilePaused)))
    }
}

fn brief_requires_reserved_profile(task: &Task, run: &Run) -> Result<bool, ProfileLaunchError> {
    let Some(profile) = run.launch().profile() else {
        return Ok(false);
    };
    let brief = BriefPolicy::parse(&task.brief().text).map_err(ProfileLaunchError::Brief)?;
    Ok(brief
        .request(run.launch().role)
        .is_some_and(|request| request.required && request.profile_id == profile.id))
}

fn limit_pause(limit: &ProviderLimit) -> SubscriptionPause {
    let reset = limit.reset_at_ms.filter(|reset| *reset > limit.ended_at_ms);
    SubscriptionPause {
        until_ms: reset.unwrap_or_else(|| limit.ended_at_ms.saturating_add(86_400_000)),
        fallback: reset.is_none(),
    }
}

/// The Settings pause on a group at `now`. A pause with a retry time lifts at
/// it; one without stays until the operator resumes the group.
fn settings_pause(profiles: &Profiles, group: &str, now: u64) -> Option<GroupPause> {
    if !profiles.paused_groups.contains(group) {
        return None;
    }
    let retry = profiles
        .pause_details
        .get(group)
        .and_then(|detail| detail.retry_at_ms);
    match retry {
        Some(reset) if reset > now => Some(GroupPause::Until {
            group: group.to_owned(),
            reset,
        }),
        Some(_) => None,
        None => Some(GroupPause::Manual {
            group: group.to_owned(),
        }),
    }
}

impl State {
    fn group_pause(&self, group: &str, now: u64) -> Result<Option<GroupPause>, ServiceError> {
        if let Some(profiles) = self.settings.profiles.as_ref()
            && let Some(pause) = settings_pause(profiles, group, now)
        {
            return Ok(Some(pause));
        }
        Ok(self
            .store
            .provider_pause(group, now)?
            .map(|reset| GroupPause::Until {
                group: group.to_owned(),
                reset,
            }))
    }

    pub(super) fn prepared_pause(&self, run: &Run) -> Result<Option<GroupPause>, ServiceError> {
        if let Some(group) = run.launch().subscription_group() {
            return self.group_pause(group, now_ms());
        }
        let Some(instance) = launch_provider_instance(run)? else {
            return Ok(None);
        };
        self.group_pause(self.launch_group(run, &instance), now_ms())
    }

    fn launch_group<'a>(&'a self, run: &'a Run, instance: &'a str) -> &'a str {
        run.launch()
            .subscription_group()
            .or_else(|| {
                let selected = run.launch().profile()?;
                let profiles = self.settings.profiles.as_ref()?;
                let profile = profiles.profiles.iter().find(|p| {
                    p.selection.id == selected.id
                        && p.selection.provider == selected.provider
                        && p.selection.model == selected.model
                })?;
                profile.group.as_deref()
            })
            .unwrap_or(instance)
    }
}

fn earliest_eligible_pause(
    candidates: &mut [Candidate<'_>],
    pauses: &[Option<GroupPause>],
    choose: impl Fn(&[Candidate<'_>]) -> Result<Option<ProfileLaunch>, ProfileLaunchError>,
) -> Option<(String, GroupPause)> {
    let deadlines: BTreeSet<_> = pauses
        .iter()
        .flatten()
        .filter_map(GroupPause::reset)
        .collect();
    for reset in deadlines.into_iter().map(Some).chain([None]) {
        for (candidate, pause) in candidates.iter_mut().zip(pauses) {
            candidate.group_available = reset
                .is_none_or(|reset| pause.as_ref().is_none_or(|pause| !pause.remaining(reset)));
        }
        if let Ok(Some(intent)) = choose(candidates) {
            return candidates
                .iter()
                .zip(pauses)
                .find(|(candidate, _)| candidate.profile.id == intent.profile().id)
                .and_then(|(candidate, pause)| {
                    pause
                        .clone()
                        .map(|pause| (candidate.profile.id.clone(), pause))
                });
        }
    }
    None
}

pub(super) fn usage(state: &State) -> UsageLevel {
    state
        .settings
        .dispatch
        .as_ref()
        .map_or(UsageLevel::default(), |dispatch| {
            dispatch.effective_usage(now_ms())
        })
}

pub(super) fn profile_reselections(task: &Task, state: &State) -> Vec<String> {
    let usage = usage(state);
    [(Role::Worker, "worker"), (Role::Reviewer, "reviewer")]
        .into_iter()
        .filter_map(|(role, label)| {
            let (saved, target) = pending_complexity_reselection(task, role, usage)?;
            Some(format!(
                "The retained {label} will be reselected on its next run because its {saved:?} profile is below the {target:?} bracket for the raised complexity."
            ))
        })
        .collect()
}
