//! One local read model for the board, next and native task rows.

use nucleus_core::{Host, Observed, Phase, Role, RunState, Task, WaitReason};
use nucleus_hosts::{HostError, NoticeOutcome, T3};
use nucleus_store::{EventDraft, TaskRow};
use tokio::time::{Duration, Instant};

use crate::{Service, ServiceError, State};

pub(super) use nucleus_core::batch::TaskAttention;

const QUIET_NOTICE_RETRY: Duration = Duration::from_mins(5);

pub(super) struct QuietNotice {
    instance: String,
    since: u64,
    pub(super) due: Instant,
}

pub(super) fn waiting_for_person(task: &Task, wait: Option<WaitReason>) -> bool {
    (task.operator_decline().is_none() && task.question().is_some())
        || wait == Some(WaitReason::Question)
        || wait.is_some_and(WaitReason::is_profile_wait)
        || waiting_for_operator_input(wait)
}

fn waiting_for_operator_input(wait: Option<WaitReason>) -> bool {
    matches!(
        wait,
        Some(
            WaitReason::Permission
                | WaitReason::Input
                | WaitReason::UsagePermission
                | WaitReason::ExternalMergeBlocked
                | WaitReason::ReviewPublicationBlocked
                | WaitReason::WorkspaceBlocked
                | WaitReason::ParentBindingBlocked
        )
    )
}

impl State {
    #[cfg(test)]
    pub(super) fn task_attention(&self, row: &TaskRow) -> Result<TaskAttention, ServiceError> {
        self.task_attention_with_dependencies(row, || {
            self.store.dependency_blocked(&row.task.identity().id)
        })
    }

    pub(super) fn task_attention_with_dependencies(
        &self,
        row: &TaskRow,
        dependencies_block: impl FnOnce() -> Result<bool, nucleus_store::StoreError>,
    ) -> Result<TaskAttention, ServiceError> {
        let own = self.single_task_attention(row, dependencies_block)?;
        if own == TaskAttention::Attention {
            return Ok(own);
        }
        let task = &row.task;
        let id = &task.identity().id;
        let ids = self.store.batch_execution_ids(id)?;
        if !ids.is_empty() {
            if matches!(
                task.question(),
                Some(nucleus_core::Question::Allowance { .. })
            ) {
                return Ok(TaskAttention::Attention);
            }
            let mut phases = Vec::with_capacity(ids.len());
            for id in ids {
                let shard = self
                    .store
                    .batch_execution(&id)?
                    .ok_or(nucleus_store::StoreError::StaleTask)?;
                let row = match self.store.row(&id) {
                    Ok(row) => row.ok_or(nucleus_store::StoreError::StaleTask)?,
                    Err(nucleus_store::StoreError::UnreadableTask(_)) => {
                        phases.push((shard.phase, TaskAttention::Attention));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let attention = if row.task.question().is_some()
                    || self.wait_reason(&id) == Some(WaitReason::EngineBlocked)
                {
                    TaskAttention::Attention
                } else {
                    self.single_task_attention(&row, || self.store.dependency_blocked(&id))?
                };
                phases.push((shard.phase, attention));
            }
            return Ok(nucleus_core::batch::aggregate_attention(phases));
        }
        Ok(own)
    }

    fn single_task_attention(
        &self,
        row: &TaskRow,
        dependencies_block: impl FnOnce() -> Result<bool, nucleus_store::StoreError>,
    ) -> Result<TaskAttention, ServiceError> {
        let task = &row.task;
        let id = &task.identity().id;
        let wait = self.wait_reason(id);
        if task.phase().is_terminal() {
            return Ok(
                if wait == Some(WaitReason::ParentBindingBlocked)
                    || self.cleanup_needs_operator_attention(task)?
                {
                    TaskAttention::Attention
                } else {
                    TaskAttention::Finished
                },
            );
        }
        if self.has_open_usage_decision(task)?
            || matches!(
                task.question(),
                Some(nucleus_core::Question::DirtyReview { .. })
            )
            || (task.operator_question().is_some() && task.operator_decline().is_none())
            || waiting_for_operator_input(wait)
            || matches!(
                wait,
                Some(WaitReason::HostObservationBlocked | WaitReason::PreparingStalled)
            )
        {
            return Ok(TaskAttention::Attention);
        }
        if self.role_is_quiet(task) {
            return Ok(TaskAttention::Attention);
        }
        let role_state = self.role_observation(task);
        match role_state {
            Some(RunState::Input | RunState::Permission | RunState::PreparingStalled) => {
                return Ok(TaskAttention::Attention);
            }
            Some(RunState::Running | RunState::Starting) => return Ok(TaskAttention::Active),
            _ => {}
        }
        if role_state.is_none()
            && (wait == Some(WaitReason::Starting)
                || ((wait == Some(WaitReason::Running)
                    || (self.waits.contains_key(id) && wait.is_none() && task.hold().is_none()))
                    && task
                        .run()
                        .is_some_and(|run| !run.revoked() && run.report().is_none())))
        {
            return Ok(TaskAttention::Active);
        }
        if task.phase() != Phase::Closing && dependencies_block()? {
            return Ok(if self.store.dependency_needs_edit(id)? {
                TaskAttention::Attention
            } else {
                TaskAttention::Waiting
            });
        }
        if task.hold().is_some() || task.question().is_some() || wait == Some(WaitReason::Question)
        {
            return Ok(TaskAttention::Waiting);
        }
        Ok(match task.phase() {
            Phase::Blocked | Phase::Error => TaskAttention::Attention,
            _ => TaskAttention::Waiting,
        })
    }

    pub(super) fn has_preparing_stalled_shard(
        &self,
        task: &Task,
    ) -> Result<bool, nucleus_store::StoreError> {
        for id in self.store.batch_execution_ids(&task.identity().id)? {
            if self.wait_reason(&id) == Some(WaitReason::PreparingStalled) {
                return Ok(true);
            }
            match self.store.row(&id) {
                Ok(Some(row))
                    if !row.task.phase().is_terminal()
                        && self.role_observation(&row.task) == Some(RunState::PreparingStalled) =>
                {
                    return Ok(true);
                }
                Ok(_) | Err(nucleus_store::StoreError::UnreadableTask(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    pub(super) fn role_is_quiet(&self, task: &Task) -> bool {
        task.run().is_some_and(|run| {
            !run.revoked()
                && run.report().is_none()
                && self.quiet_roles.get(&task.identity().id) == Some(&run.launch().instance)
        })
    }

    pub(super) fn role_observation(&self, task: &nucleus_core::Task) -> Option<RunState> {
        let run = task.run().filter(|run| !run.revoked())?;
        let (instance, state) = self.role_observations.get(&task.identity().id)?;
        (instance == &run.launch().instance).then_some(*state)
    }
}

impl Service {
    pub(super) async fn observe_run_routing(
        &self,
        row: &TaskRow,
        run: &nucleus_core::Run,
        routing: &nucleus_hosts::RunRouting,
    ) -> Result<(), ServiceError> {
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        if self.lookup(&state, id)?.version != row.version {
            return Err(nucleus_store::StoreError::StaleTask.into());
        }
        let mut audit = crate::event("run_routing_observed");
        audit.detail = serde_json::json!({"presentation":[nucleus_core::acp::lifecycle::Milestone::RunRouting {
            instance: run.launch().instance.clone(),
            provider_instance: routing.provider.clone(),
            provider: self.host.cached_provider_family(&routing.provider),
            model: routing.model.clone(),
        }]}).to_string();
        if state.store.claim_task_effect(id, &audit, false)?.is_some() {
            self.publish(id, row.version);
        }
        Ok(())
    }

    pub(super) async fn observe_role_state(
        &self,
        row: &TaskRow,
        observation: &Observed<Host>,
    ) -> Result<(), ServiceError> {
        let Observed::Known(Host::Current {
            instance,
            state: run_state,
        }) = observation
        else {
            return Ok(());
        };
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        if self.lookup(&state, id)?.version != row.version {
            return Err(nucleus_store::StoreError::StaleTask.into());
        }
        let next = (instance.clone(), *run_state);
        if state.role_observations.get(id) != Some(&next) {
            state.role_observations.insert(id.clone(), next);
            self.title_wake.notify_one();
            self.publish(id, row.version);
            self.publish_batch_progress(&mut state, id)?;
        }
        Ok(())
    }
}

impl Service {
    pub(super) async fn observe_role_progress(
        &self,
        row: &TaskRow,
        run: &nucleus_core::Run,
        observation: &Observed<Host>,
        progress: Option<u64>,
    ) -> Result<(), ServiceError> {
        if matches!(observation, Observed::Unknown) {
            return Ok(());
        }
        let quiet = role_quiet(run, observation, progress, crate::now_ms());
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        if self.lookup(&state, id)?.version != row.version {
            return Err(nucleus_store::StoreError::StaleTask.into());
        }
        let changed = if quiet {
            state
                .quiet_roles
                .insert(id.clone(), run.launch().instance.clone())
                .as_ref()
                != Some(&run.launch().instance)
        } else {
            state.quiet_roles.remove(id).is_some()
        };
        if changed {
            self.title_wake.notify_one();
            self.publish(id, row.version);
            self.publish_batch_progress(&mut state, id)?;
        }
        if !quiet {
            state.quiet_notices.remove(id);
        } else if changed && let Some((sent, updated)) = run.last_send_at_ms().zip(progress) {
            let since = sent.max(updated);
            let detail = quiet_notice_detail(&run.launch().instance, since);
            if !state.store.task_effect_recorded_after(
                id,
                "role_quiet_notified",
                &detail,
                "role_quiet_notice_not_sent",
            )? {
                let elapsed = state
                    .store
                    .last_task_effect_at(id, "role_quiet_notice_attempt", &detail)?
                    .map_or(u64::MAX, |at| {
                        crate::now_ms().saturating_sub(u64::try_from(at).unwrap_or(0))
                    });
                let remaining = 300_000_u64.saturating_sub(elapsed);
                let due = Instant::now() + Duration::from_millis(remaining);
                state.quiet_notices.insert(
                    id.clone(),
                    QuietNotice {
                        instance: run.launch().instance.clone(),
                        since,
                        due,
                    },
                );
                state
                    .schedule
                    .wake(id, due, crate::schedule::Priority::Wake);
                self.wake.notify_one();
            }
        }
        let now = Instant::now();
        let attempt = state.quiet_notices.get_mut(id).and_then(|notice| {
            if quiet && notice.instance == run.launch().instance && notice.due <= now {
                notice.due = now + QUIET_NOTICE_RETRY;
                Some((notice.since, notice.due))
            } else {
                None
            }
        });
        if let Some((since, due)) = attempt {
            let mut audit = crate::event("role_quiet_notice_attempt");
            audit.detail = quiet_notice_detail(&run.launch().instance, since);
            state.store.record_task_effect(id, &audit)?;
            state
                .schedule
                .wake(id, due, crate::schedule::Priority::Wake);
            self.wake.notify_one();
        }
        drop(state);
        if let Some((since, _)) = attempt {
            match self.notify_quiet_role(row, run, since).await {
                Ok(true) => {
                    let mut state = self.state.lock().await;
                    if state.quiet_notices.get(id).is_some_and(|notice| {
                        notice.instance == run.launch().instance && notice.since == since
                    }) {
                        state.quiet_notices.remove(id);
                    }
                }
                Ok(false) => {}
                Err(error) => service_log!("{id}: quiet role notice deferred: {error}"),
            }
        }
        Ok(())
    }

    async fn notify_quiet_role(
        &self,
        row: &TaskRow,
        run: &nucleus_core::Run,
        since: u64,
    ) -> Result<bool, ServiceError> {
        let _fence = self.effect(row).await?;
        let id = &row.task.identity().id;
        let instance = &run.launch().instance;
        let mut audit = crate::event("role_quiet_notified");
        audit.detail = quiet_notice_detail(instance, since);
        if self.state.lock().await.store.task_effect_recorded_after(
            id,
            &audit.kind,
            &audit.detail,
            "role_quiet_notice_not_sent",
        )? {
            return Ok(true);
        }
        let Some(thread) = self.responsible_planner(&row.task).await? else {
            return Ok(false);
        };
        let (role, phase) = match run.launch().role {
            Role::Worker => ("worker", "working"),
            Role::Reviewer => ("reviewer", "reviewing"),
        };
        let (provider, model) = run.launch().profile().map_or_else(
            || ("unknown".to_owned(), "unknown".to_owned()),
            |profile| (format!("{:?}", profile.provider), profile.model.clone()),
        );
        let minutes = crate::now_ms().saturating_sub(since) / 60_000;
        let text = format!(
            "{}: {}\nThe {role} ({provider}, {model}) has had no progress for {minutes} minutes.\nInspect the role; to restart it: nucleus move {id} {phase}",
            row.reference(),
            crate::titles::brief_title(&row.task)
        );
        // A proven rejection needs a fresh command ID; an uncertain write remains claimed.
        let command = format!(
            "task-{id}-quiet-{instance}-{since}-{}",
            crate::planning::new_id("notice")?
        );
        let mut attempt = T3::prepare_notice(thread, command, &text)?;
        let Some((authorization, _permit)) = self.prepare_planner_notice(row, &attempt).await?
        else {
            return Ok(false);
        };
        let dispatch = authorization.record(&mut attempt)?;
        if self
            .state
            .lock()
            .await
            .store
            .claim_task_effect_after(id, &audit, false, Some("role_quiet_notice_not_sent"))?
            .is_some()
        {
            // Claim before the write: an uncertain delivery must never be retried blindly.
            let outcome = self.send_notice_preserving_snooze(Some(id), dispatch).await;
            return self.finish_quiet_notice(id, &audit, outcome).await;
        }
        Ok(true)
    }

    async fn finish_quiet_notice(
        &self,
        id: &str,
        audit: &EventDraft,
        outcome: Result<NoticeOutcome, HostError>,
    ) -> Result<bool, ServiceError> {
        if matches!(
            outcome,
            Ok(NoticeOutcome::NotSent(_) | NoticeOutcome::Rejected)
        ) {
            let mut refusal = crate::event("role_quiet_notice_not_sent");
            refusal.detail.clone_from(&audit.detail);
            self.state
                .lock()
                .await
                .store
                .record_task_effect(id, &refusal)?;
            return Ok(false);
        }
        Ok(true)
    }
}

fn quiet_notice_detail(instance: &str, since: u64) -> String {
    serde_json::json!({"instance": instance, "since": since}).to_string()
}

fn role_quiet(
    run: &nucleus_core::Run,
    observation: &Observed<Host>,
    progress: Option<u64>,
    now: u64,
) -> bool {
    const QUIET_MS: u64 = 60 * 60 * 1_000;
    matches!(observation, Observed::Known(Host::Current { instance, state: RunState::Running | RunState::IdleWithoutTerminalRun }) if instance == &run.launch().instance)
        && !run.revoked()
        && run.report().is_none()
        && run
            .last_send_at_ms()
            .zip(progress)
            .is_some_and(|(sent, updated)| now.saturating_sub(sent.max(updated)) >= QUIET_MS)
}

#[cfg(test)]
mod quiet_tests {
    use super::*;
    use nucleus_core::{Entry, Head};

    #[tokio::test]
    async fn proven_unsent_reopens_the_durable_claim_but_uncertain_delivery_does_not() {
        let (_home, service) =
            crate::tests::fixture(nucleus_forge::GitHub::new("fixture").unwrap());
        let (task, _, _) =
            crate::tests::reservation("quiet-outcome", Entry::Brief, &service.fixture().start);
        let id = &task.identity().id;
        let mut audit = crate::event("role_quiet_notified");
        audit.detail = "quiet-spell".into();
        {
            let mut state = service.state.lock().await;
            state
                .store
                .create_with_facts(
                    &task,
                    &crate::event("fixture"),
                    nucleus_store::TaskAdmissionFacts::default(),
                )
                .unwrap();
            assert!(
                state
                    .store
                    .claim_task_effect(id, &audit, false)
                    .unwrap()
                    .is_some()
            );
        }
        assert!(
            !service
                .finish_quiet_notice(
                    id,
                    &audit,
                    Ok(NoticeOutcome::NotSent(HostError::Unavailable))
                )
                .await
                .unwrap()
        );
        {
            let mut state = service.state.lock().await;
            assert!(
                state
                    .store
                    .claim_task_effect_after(id, &audit, false, Some("role_quiet_notice_not_sent"))
                    .unwrap()
                    .is_some()
            );
        }
        assert!(
            service
                .finish_quiet_notice(id, &audit, Err(HostError::Unavailable))
                .await
                .unwrap()
        );
        assert!(
            service
                .state
                .lock()
                .await
                .store
                .task_effect_recorded_after(
                    id,
                    &audit.kind,
                    &audit.detail,
                    "role_quiet_notice_not_sent"
                )
                .unwrap()
        );
    }

    #[test]
    fn quiet_requires_exact_running_observation_and_resets_on_progress() {
        let (mut task, _, _) = crate::tests::reservation(
            "quiet",
            Entry::Brief,
            &"a".repeat(40).parse::<Head>().unwrap(),
        );
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, 1).unwrap();
        let run = task.run().unwrap();
        let running = Observed::Known(Host::Current {
            instance: instance.clone(),
            state: RunState::Running,
        });
        assert!(!role_quiet(run, &running, Some(1), 3_600_000));
        assert!(role_quiet(run, &running, Some(1), 3_600_001));
        let idle = Observed::Known(Host::Current {
            instance: instance.clone(),
            state: RunState::IdleWithoutTerminalRun,
        });
        assert!(role_quiet(run, &idle, Some(1), 3_600_001));
        assert!(!role_quiet(run, &idle, Some(3_600_000), 3_600_001));
        assert!(!role_quiet(run, &running, Some(3_600_000), 3_600_001));
        assert!(!role_quiet(run, &running, None, 9_000_000));
        assert!(!role_quiet(run, &Observed::Unknown, Some(1), 9_000_000));
        assert!(!role_quiet(
            run,
            &Observed::Known(Host::Current {
                instance,
                state: RunState::Input
            }),
            Some(1),
            9_000_000
        ));
    }
}
