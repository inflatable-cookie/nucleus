//! Milestone barrier reconciliation, QA task admission, and wakeup acknowledgement.

use std::time::Duration;

use nucleus_core::{Authority, Entry, Head, Identity, Task};
use nucleus_store::{
    TaskAdmissionFacts,
    planning::{
        CloseMilestoneInput, MilestoneWakeup, MilestoneWriteResult, PendingMilestoneQaAdmission,
    },
};

use crate::{
    ControllerScope, Service, ServiceError, State, event, now_ms,
    planning::{new_id, stamp},
    schedule::Priority,
    volume::Limit,
};

pub(crate) struct MilestoneCloseCall<'a> {
    pub project: Option<&'a str>,
    pub id: &'a str,
    pub expected_revision: i64,
    pub input: CloseMilestoneInput,
    pub request_id: Option<&'a str>,
    pub caller: &'a Authority,
    pub scope: &'a ControllerScope,
}

impl Service {
    pub(crate) async fn close_milestone(
        &self,
        call: MilestoneCloseCall<'_>,
    ) -> Result<MilestoneWriteResult, ServiceError> {
        let (mut state, project) = self
            .planning_state_in_scope(call.project, call.scope)
            .await?;
        let saved = state.store.close_milestone(
            &project,
            call.id,
            call.expected_revision,
            &call.input,
            call.request_id,
            stamp(call.caller),
        )?;
        if !saved.receipt.replayed {
            self.milestone_changed();
        }
        Ok(saved)
    }

    pub(crate) async fn milestone_wakeups(
        &self,
        project: Option<&str>,
        scope: &ControllerScope,
    ) -> Result<Vec<MilestoneWakeup>, ServiceError> {
        let (state, project) = self.planning_read_in_scope(project, scope).await?;
        Ok(state.store.pending_milestone_wakeups(&project)?)
    }

    pub(crate) async fn acknowledge_milestone_wakeup(
        &self,
        project: Option<&str>,
        id: &str,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<(), ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        state
            .store
            .acknowledge_milestone_wakeup(&project, id, stamp(caller))?;
        self.milestone_changed();
        Ok(())
    }

    pub(super) fn milestone_changed(&self) {
        self.planning_changes.send_replace(());
        self.tell_wake.notify_one();
    }

    /// Re-read committed task and planning evidence on either kind of change,
    /// on startup, and periodically if a notification was lost.
    pub(super) async fn watch_milestones(&self) {
        let mut tasks = self.changes.subscribe();
        let mut planning = self.planning_changes.subscribe();
        loop {
            if let Err(error) = self.reconcile_milestones().await {
                service_log!("milestones: {error}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            tokio::select! {
                _ = tasks.recv() => while tasks.try_recv().is_ok() {},
                _ = planning.changed() => {},
                () = tokio::time::sleep(Duration::from_secs(30)) => {},
            }
        }
    }

    /// Reconcile milestone barriers, admit pending Milestone QA tasks, and evaluate QA outcomes.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read or written.
    pub async fn reconcile_milestones(&self) -> Result<(), ServiceError> {
        self.storage.database().verify()?;
        let pending = {
            let mut state = self.state.lock().await;
            let State {
                store, settings, ..
            } = &mut *state;
            let changed = store.reconcile_milestones_store(now_ms(), |project| {
                settings.require_active_project(project).is_ok()
            })?;
            if changed {
                self.milestone_changed();
            }
            store.pending_milestone_qa_admissions(|project| {
                settings.require_active_project(project).is_ok()
            })?
        };
        for item in pending {
            if let Err(error) = self.admit_pending_milestone_qa(&item).await {
                service_log!(
                    "milestone QA admission {}/{} attempt {}: {error}",
                    item.project_id,
                    item.milestone_id,
                    item.attempt
                );
            }
        }
        Ok(())
    }

    async fn admit_pending_milestone_qa(
        &self,
        pending: &PendingMilestoneQaAdmission,
    ) -> Result<(), ServiceError> {
        let admission_key = format!(
            "milestone:{}:{}:{}",
            pending.project_id, pending.milestone_id, pending.attempt
        );
        let (route, origin_thread) = {
            let mut state = self.state.lock().await;
            if let Some(existing) = state
                .store
                .existing_milestone_qa_task(&pending.project_id, &admission_key)?
            {
                let linked = state.store.link_existing_milestone_qa_task(
                    &pending.project_id,
                    &pending.milestone_id,
                    pending.attempt,
                    pending.pin_sha.as_deref(),
                    &existing,
                    now_ms(),
                )?;
                if linked {
                    self.milestone_changed();
                }
                return Ok(());
            }
            let route = self.planning_repository(
                &mut state,
                &ControllerScope::default(),
                Some(&pending.project_id),
                None,
                true,
            )?;
            let origin_thread = state
                .settings
                .projects
                .as_ref()
                .and_then(|all| all.projects.get(&pending.project_id))
                .and_then(|project| project.planner_claim.as_ref())
                .map(|claim| claim.thread.clone());
            (route, origin_thread)
        };
        let task_id = new_id("t")?;
        let identity = Identity {
            id: task_id,
            reference: admission_key.clone(),
            repository: route.repository.clone(),
            base: route.base.clone(),
            entry: Entry::Brief,
            origin_thread,
        };
        let head = self
            .capture_and_pin_qa_head(pending, &identity, &route, &admission_key)
            .await?;
        self.commit_milestone_qa_task(pending, identity, route.checkout, head)
            .await
    }

    async fn capture_and_pin_qa_head(
        &self,
        pending: &PendingMilestoneQaAdmission,
        identity: &Identity,
        route: &crate::enrollment::PlanningRepository,
        admission_key: &str,
    ) -> Result<Head, ServiceError> {
        let expected_pin = pending
            .pin_sha
            .as_deref()
            .map(str::parse::<Head>)
            .transpose()
            .map_err(|_| ServiceError::Input)?;
        if expected_pin.is_none() {
            let worktrees = self.worktrees();
            if let Ok(checkout) =
                worktrees.registered(&route.checkout, &route.repository, admission_key)
            {
                let base = route.base.clone();
                let turn = self.merges.fetch_turn(checkout.repository());
                if let Err(error) = self
                    .fetch_registered(&checkout, turn.lock_owned().await, Limit::Check, move |c| {
                        c.fetch_base(&base)
                    })
                    .await
                {
                    service_log!(
                        "milestone QA fetch_base {}/{}: {error}",
                        pending.project_id,
                        pending.milestone_id
                    );
                }
            }
        }
        let head = self
            .capture_report_base(identity, route, expected_pin.as_ref())
            .await?;
        if expected_pin.is_none() {
            let mut state = self.state.lock().await;
            state.store.record_milestone_qa_pin(
                &pending.project_id,
                &pending.milestone_id,
                pending.attempt,
                head.as_str(),
                now_ms(),
            )?;
        }
        Ok(head)
    }

    async fn commit_milestone_qa_task(
        &self,
        pending: &PendingMilestoneQaAdmission,
        identity: Identity,
        checkout: std::path::PathBuf,
        head: Head,
    ) -> Result<(), ServiceError> {
        let brief = build_milestone_qa_brief(pending, head.as_str());
        let task = Task::new_report_only(
            identity,
            brief,
            pending.project_id.clone(),
            Some((pending.report_lane_key.clone(), head)),
        );
        let affected_tests = self.affected_tests(&task, checkout).await;
        let mut state = self.state.lock().await;
        let facts = TaskAdmissionFacts {
            prerequisites: &[],
            usage_permission: None,
            affected_tests,
            batch: None,
            runway_lane: None,
        };
        if state
            .store
            .admit_milestone_qa_task(
                &pending.project_id,
                &pending.milestone_id,
                pending.attempt,
                task.report_task()
                    .and_then(|report| report.planning_base.as_ref())
                    .map_or("", Head::as_str),
                &task,
                &event("admitted"),
                facts,
                now_ms(),
            )?
            .is_some()
        {
            state.apply_task_wait(&task, None, true);
            state.enqueue_capacity(&task)?;
            self.wake_task(&mut state, &task.identity().id, 1, Priority::Wake);
            self.milestone_changed();
        }
        Ok(())
    }
}

fn build_milestone_qa_brief(pending: &PendingMilestoneQaAdmission, pin_sha: &str) -> String {
    let members = if pending.members.is_empty() {
        "-".to_owned()
    } else {
        pending.members.join(", ")
    };
    let scope = if pending.scope.trim().is_empty() {
        "No additional scope notes recorded."
    } else {
        pending.scope.trim()
    };
    let display_title = pending.title.trim().replace(['\r', '\n'], " ");
    let raw_header = format!(
        "Milestone QA: {display_title} ({} attempt {})",
        pending.milestone_id, pending.attempt
    );
    let quoted_title = serde_json::to_string(&raw_header).unwrap_or_else(|_| {
        format!(
            "\"Milestone QA: {} attempt {}\"",
            pending.milestone_id, pending.attempt
        )
    });
    [
        "---".to_owned(),
        format!("title: {quoted_title}"),
        "queue:".to_owned(),
        "  complexity: medium".to_owned(),
        "  weight: heavy".to_owned(),
        format!("  lanes: [{lane}]", lane = pending.report_lane_key),
        "  reportOnly: true".to_owned(),
        format!("  reportLane: {lane}", lane = pending.report_lane_key),
        "---".to_owned(),
        format!("# Milestone QA: {display_title}"),
        String::new(),
        format!(
            "Run repository Milestone QA against the pinned commit `{pin_sha}` for milestone `{milestone_id}` (attempt `{attempt}`) in project `{project}`.",
            milestone_id = pending.milestone_id,
            attempt = pending.attempt,
            project = pending.project_id,
        ),
        String::new(),
        "## Scope".to_owned(),
        String::new(),
        scope.to_owned(),
        String::new(),
        format!("Member lanes: {members}"),
        String::new(),
        "## Deliverable".to_owned(),
        String::new(),
        format!(
            "Follow `docs/knowledge/contracts/milestone-qa.md` and record the machine-readable YAML block (`pinSha`, `verdict`, `slices`, and `faults`) in lane `{lane}`, then report `report_ready` with the exact lane artifact.",
            lane = pending.report_lane_key,
        ),
        String::new(),
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use nucleus_core::profiles::BriefPolicy;
    use nucleus_store::planning::MilestoneTargetKind;

    use super::*;

    #[test]
    fn milestone_qa_brief_quotes_titles_with_yaml_delimiters() {
        let pending = PendingMilestoneQaAdmission {
            project_id: "proj".into(),
            milestone_id: "ms-1".into(),
            attempt: 1,
            title: "Cut 2: fix #1869 \"quoted\" header".into(),
            scope: "Verify end-to-end".into(),
            target_kind: MilestoneTargetKind::Release,
            report_lane_key: "qa".into(),
            pin_sha: None,
            members: vec!["lane-a".into()],
        };
        let brief = build_milestone_qa_brief(&pending, "0123456789abcdef0123456789abcdef01234567");
        let parsed = BriefPolicy::parse(&brief).expect("valid YAML frontmatter");
        assert_eq!(parsed.report_only, Some(true));
        assert_eq!(parsed.report_lane.as_deref(), Some("qa"));
    }
}
