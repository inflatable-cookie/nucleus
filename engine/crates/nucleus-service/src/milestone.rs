//! Milestone barrier reconciliation, QA task admission, and planner wakeups.

use std::time::Duration;

use nucleus_core::{Authority, Entry, Head, Identity, Task};
use nucleus_store::{
    TaskAdmissionFacts,
    planning::{
        CloseMilestoneInput, MilestoneWriteResult, PendingMilestoneQaAdmission, QaTaskAdmission,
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
                &state,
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
            .capture_and_pin_qa_head(pending, &identity, &route)
            .await?;
        self.commit_milestone_qa_task(pending, identity, route.checkout, head)
            .await
    }

    async fn capture_and_pin_qa_head(
        &self,
        pending: &PendingMilestoneQaAdmission,
        identity: &Identity,
        route: &crate::enrollment::PlanningRepository,
    ) -> Result<Head, ServiceError> {
        let expected_pin = pending
            .pin_sha
            .as_deref()
            .map(str::parse::<Head>)
            .transpose()
            .map_err(|_| ServiceError::Input)?;
        if expected_pin.is_none() {
            let worktrees = self.worktrees();
            let checkout =
                worktrees.registered(&route.checkout, &route.repository, &identity.id)?;
            let base = route.base.clone();
            let turn = self.merges.fetch_turn(checkout.repository());
            self.fetch_registered(&checkout, turn.lock_owned().await, Limit::Check, move |c| {
                c.fetch_base(&base)
            })
            .await?;
        }
        let pin_mode = expected_pin.as_ref().map_or(
            crate::report_only::ReportBasePin::CurrentTip,
            crate::report_only::ReportBasePin::Recorded,
        );
        let head = self.capture_report_base(identity, route, pin_mode).await?;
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
            .admit_milestone_qa_task(QaTaskAdmission {
                project: &pending.project_id,
                milestone_id: &pending.milestone_id,
                attempt: pending.attempt,
                pin_sha: task
                    .report_task()
                    .and_then(|report| report.planning_base.as_ref())
                    .map_or("", Head::as_str),
                task: &task,
                event: &event("admitted"),
                facts,
                at_ms: now_ms(),
            })?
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
    use std::sync::{Arc, Mutex as StdMutex};

    use axum::{Json, Router, routing::get};
    use nucleus_core::profiles::BriefPolicy;
    use nucleus_forge::GitHub;
    use nucleus_store::planning::{
        CreateMilestoneInput, LaneDisposition, LaneDocument, MilestoneTargetKind, WriteAt,
    };
    use serde_json::json;

    use super::*;

    async fn milestone_service_fixture() -> (
        tempfile::TempDir,
        Service,
        Arc<StdMutex<Head>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (home, mut service) =
            crate::tests::registry_fixture(GitHub::new("fixture").expect("forge"));
        let start = service.fixture().start.clone();
        let forge_head = Arc::new(StdMutex::new(start));
        let branch_head = Arc::clone(&forge_head);
        let list_head = Arc::clone(&forge_head);
        let (forge, forge_server) = crate::tests::serve_forge(
            Router::new()
                .route(
                    &format!("/repos/{}/branches/main", crate::tests::REPOSITORY),
                    get(move || {
                        let sha = branch_head.lock().unwrap().clone();
                        async move { Json(json!({"name": "main", "commit": {"sha": sha}})) }
                    }),
                )
                .route(
                    &format!("/repos/{}/branches", crate::tests::REPOSITORY),
                    get(move || {
                        let sha = list_head.lock().unwrap().clone();
                        async move { Json(vec![json!({"name": "main", "commit": {"sha": sha}})]) }
                    }),
                ),
        )
        .await;
        service.forge = forge;
        (home, service, forge_head, forge_server)
    }

    fn push_upstream_commit(home: &tempfile::TempDir, name: &str, message: &str) -> Head {
        let remote = home.path().join("remote.git");
        let upstream = home.path().join(name);
        crate::tests::git(
            home.path(),
            &[
                "clone",
                remote.to_str().unwrap(),
                upstream.to_str().unwrap(),
            ],
        );
        crate::tests::create_fixture_commit(&upstream, message);
        crate::tests::git(&upstream, &["push", "origin", "main"]);
        crate::tests::git(&upstream, &["rev-parse", "HEAD"])
            .parse()
            .expect("pushed upstream head")
    }

    async fn seed_closed_milestone(service: &Service, milestone_id: &str, lane_key: &str) {
        let mut state = service.state.lock().await;
        let project = crate::tests::REGISTERED_PROJECT;
        let stamp = WriteAt {
            actor: "planner",
            at_ms: 100,
        };
        if state.store.lane(project, "qa").unwrap().is_none() {
            state
                .store
                .put_lane(
                    project,
                    "qa",
                    0,
                    LaneDocument {
                        title: "QA".into(),
                        aim: "Qualify".into(),
                        document: String::new(),
                    },
                    stamp,
                )
                .unwrap();
        }
        state
            .store
            .put_lane(
                project,
                lane_key,
                0,
                LaneDocument {
                    title: lane_key.into(),
                    aim: "Ship".into(),
                    document: String::new(),
                },
                stamp,
            )
            .unwrap();
        state
            .store
            .create_milestone(
                project,
                &CreateMilestoneInput {
                    id: Some(milestone_id.into()),
                    title: format!("Milestone {milestone_id}"),
                    scope: "Verify".into(),
                    target_kind: MilestoneTargetKind::MilestoneQa,
                    report_lane_key: Some("qa".into()),
                    lanes: vec![lane_key.into()],
                },
                Some(&format!("req-{milestone_id}")),
                stamp,
            )
            .unwrap();
        state
            .store
            .set_lane_status(
                project,
                lane_key,
                LaneDisposition::Done {
                    note: "Complete".into(),
                },
                stamp,
            )
            .unwrap();
    }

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

    #[tokio::test]
    async fn milestone_qa_fetches_new_base_commit_before_pinning_and_surfaces_fetch_errors() {
        let (home, service, forge_head, forge_server) = milestone_service_fixture().await;
        let checkout = service.fixture().checkout;

        // Advance origin/main without fetching in the registered checkout.
        let advanced = push_upstream_commit(&home, "upstream-fetch", "advance origin main");
        *forge_head.lock().unwrap() = advanced.clone();
        assert!(
            !std::process::Command::new("git")
                .args([
                    "-C",
                    checkout.to_str().unwrap(),
                    "cat-file",
                    "-e",
                    &format!("{advanced}^{{commit}}"),
                ])
                .status()
                .unwrap()
                .success(),
            "registered checkout must not yet contain the new origin/main commit"
        );

        seed_closed_milestone(&service, "ms-fetch", "lane-fetch").await;
        service.reconcile_milestones().await.unwrap();

        let (pin_sha, task_id) = {
            let state = service.state.lock().await;
            let milestone = state
                .store
                .milestone(crate::tests::REGISTERED_PROJECT, "ms-fetch")
                .unwrap()
                .unwrap();
            let barrier = milestone.current_barrier.expect("barrier opened");
            (barrier.pin_sha, barrier.qa_task_id)
        };
        assert_eq!(pin_sha.as_deref(), Some(advanced.as_str()));
        let task_id = task_id.expect("QA task admitted after fetching origin/main");
        let row = service.task(&task_id).await.unwrap();
        assert_eq!(
            row.task.report_task().unwrap().planning_base.as_ref(),
            Some(&advanced)
        );

        // A failing fetch surfaces an error instead of being swallowed.
        seed_closed_milestone(&service, "ms-fetch-err", "lane-fetch-err").await;
        let pending = {
            let mut state = service.state.lock().await;
            state
                .store
                .reconcile_milestones_store(200, |_| true)
                .unwrap();
            state
                .store
                .pending_milestone_qa_admissions(|_| true)
                .unwrap()
                .into_iter()
                .find(|item| item.milestone_id == "ms-fetch-err")
                .expect("pending milestone QA admission")
        };
        crate::tests::git(&checkout, &["config", "core.sshCommand", "false"]);
        let error = service
            .admit_pending_milestone_qa(&pending)
            .await
            .expect_err("fetch failure must be surfaced");
        assert!(
            matches!(error, ServiceError::Workspace(_)),
            "expected Workspace error from failed fetch, got {error:?}"
        );

        drop(home);
        forge_server.abort();
    }

    #[tokio::test]
    async fn recorded_milestone_qa_pin_admits_after_main_moves() {
        let (home, service, forge_head, forge_server) = milestone_service_fixture().await;
        let checkout = service.fixture().checkout;
        let recorded_pin = service.fixture().start;

        // Seed a closed milestone and record its pin before origin/main moves on.
        seed_closed_milestone(&service, "ms-pinned-behind", "lane-pinned-behind").await;
        {
            let mut state = service.state.lock().await;
            state
                .store
                .reconcile_milestones_store(200, |_| true)
                .unwrap();
            state
                .store
                .record_milestone_qa_pin(
                    crate::tests::REGISTERED_PROJECT,
                    "ms-pinned-behind",
                    1,
                    recorded_pin.as_str(),
                    201,
                )
                .unwrap();
        }

        // Advance origin/main past the recorded pin.
        let moved_main = push_upstream_commit(&home, "upstream-moved", "move main past pin");
        *forge_head.lock().unwrap() = moved_main.clone();
        assert_ne!(recorded_pin, moved_main);

        // 1. Local checkout still at recorded_pin; admission succeeds against recorded_pin.
        service.reconcile_milestones().await.unwrap();
        let task_id = {
            let state = service.state.lock().await;
            let barrier = state
                .store
                .milestone(crate::tests::REGISTERED_PROJECT, "ms-pinned-behind")
                .unwrap()
                .unwrap()
                .current_barrier
                .expect("barrier");
            assert_eq!(barrier.pin_sha.as_deref(), Some(recorded_pin.as_str()));
            barrier
                .qa_task_id
                .expect("QA task admitted against recorded pin")
        };
        let row = service.task(&task_id).await.unwrap();
        assert_eq!(
            row.task.report_task().unwrap().planning_base.as_ref(),
            Some(&recorded_pin)
        );

        // 2. Local checkout fast-forwarded to moved_main (clean, published); admission still succeeds against recorded_pin.
        crate::tests::git(&checkout, &["pull", "--ff-only", "origin", "main"]);
        assert_eq!(
            crate::tests::git(&checkout, &["rev-parse", "HEAD"]),
            moved_main.as_str()
        );
        seed_closed_milestone(&service, "ms-pinned-ff", "lane-pinned-ff").await;
        {
            let mut state = service.state.lock().await;
            state
                .store
                .reconcile_milestones_store(300, |_| true)
                .unwrap();
            state
                .store
                .record_milestone_qa_pin(
                    crate::tests::REGISTERED_PROJECT,
                    "ms-pinned-ff",
                    1,
                    recorded_pin.as_str(),
                    301,
                )
                .unwrap();
        }
        service.reconcile_milestones().await.unwrap();
        let task_id = {
            let state = service.state.lock().await;
            let barrier = state
                .store
                .milestone(crate::tests::REGISTERED_PROJECT, "ms-pinned-ff")
                .unwrap()
                .unwrap()
                .current_barrier
                .expect("barrier");
            assert_eq!(barrier.pin_sha.as_deref(), Some(recorded_pin.as_str()));
            barrier
                .qa_task_id
                .expect("QA task admitted against recorded pin after local fast-forward")
        };
        let row = service.task(&task_id).await.unwrap();
        assert_eq!(
            row.task.report_task().unwrap().planning_base.as_ref(),
            Some(&recorded_pin)
        );

        drop(home);
        forge_server.abort();
    }
}
