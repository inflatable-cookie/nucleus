//! Automatic admission of pinned milestone QA tasks.

use std::time::Duration;

use nucleus_core::{Authority, Entry, Head, Identity, Task};
use nucleus_store::{
    TaskAdmissionFacts,
    planning::{CloseMilestoneInput, Milestone, PendingMilestoneQaAdmission, QaTaskAdmission},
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
    pub caller: &'a Authority,
    pub scope: &'a ControllerScope,
}

impl Service {
    pub(crate) async fn close_milestone(
        &self,
        call: MilestoneCloseCall<'_>,
    ) -> Result<Milestone, ServiceError> {
        let (mut state, project) = self
            .planning_state_in_scope(call.project, call.scope)
            .await?;
        let saved = state.store.close_milestone(
            &project,
            call.id,
            call.expected_revision,
            &call.input,
            stamp(call.caller),
        )?;
        self.milestone_changed();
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

    /// Reconcile milestone verdicts and admit pending Milestone QA tasks.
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
                    "milestone QA admission {}/{}: {error}",
                    item.project_id,
                    item.milestone_id
                );
            }
        }
        Ok(())
    }

    async fn admit_pending_milestone_qa(
        &self,
        pending: &PendingMilestoneQaAdmission,
    ) -> Result<(), ServiceError> {
        let (route, origin_thread) = {
            let state = self.state.lock().await;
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
            reference: task_id.clone(),
            id: task_id,
            repository: route.repository.clone(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread,
        };
        let worktrees = self.worktrees();
        let checkout = worktrees.registered(&route.checkout, &route.repository, &identity.id)?;
        let turn = self.merges.fetch_turn(checkout.repository());
        self.fetch_registered(
            &checkout,
            turn.lock_owned().await,
            Limit::Check,
            |checkout| checkout.fetch_base("main"),
        )
        .await?;
        let head = self
            .capture_report_base(
                &identity,
                &route,
                crate::report_only::ReportBasePin::CurrentTip,
            )
            .await?;
        self.commit_milestone_qa_task(pending, identity, route.checkout, head)
            .await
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
        if state
            .settings
            .require_active_project(&pending.project_id)
            .is_err()
        {
            return Ok(());
        }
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
                pending,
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
    let raw_header = format!("Milestone QA: {display_title} ({})", pending.milestone_id);
    let quoted_title = serde_json::to_string(&raw_header).expect("string serializes as JSON");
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
            "Run repository Milestone QA against the pinned commit `{pin_sha}` for milestone `{milestone_id}` in project `{project}`.",
            milestone_id = pending.milestone_id,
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
            "Run the repository's own full QA selectors (its `effigy qa` list, or the equivalent in its `AGENTS.md`) from a clean checkout of `{pin_sha}`, one run key per selector, and record the result in lane `{lane}`. Write each selector into the lane document as soon as it settles, then report `report_ready` with the exact lane artifact (`key`, `version`, `digest`).",
            lane = pending.report_lane_key,
        ),
        String::new(),
        "The lane document must contain this machine-readable YAML block (fenced as ```yaml or as frontmatter). Nucleus refuses `report_ready` and acceptance when it is incomplete:".to_owned(),
        String::new(),
        "```yaml".to_owned(),
        format!("pinSha: \"{pin_sha}\""),
        "verdict: pass # pass | fail | incomplete".to_owned(),
        "slices:".to_owned(),
        "  - selector: \"engine:fmt\"".to_owned(),
        "    runKey: \"qa-<sha7>-engine-fmt\"".to_owned(),
        "    exitCode: 0".to_owned(),
        "    counts: \"1 passed, 0 failed, 0 skipped\"".to_owned(),
        "    log: \"effigy run logs qa-<sha7>-engine-fmt\"".to_owned(),
        "    failing: false".to_owned(),
        "faults: []".to_owned(),
        "```".to_owned(),
        String::new(),
        "- `pinSha` is the full 40-character pinned commit above.".to_owned(),
        "- Every slice carries all six fields: `selector`, `runKey`, `exitCode` (an integer), `counts` (the runner's printed test counts), `log` (the retained log path or key) and `failing` (`true` when `exitCode` is not 0).".to_owned(),
        "- List a slice for every selector that ran. A selector that never ran is left out and the verdict is `incomplete`, never `pass`.".to_owned(),
        "- `faults` holds execution or cleanup faults (infrastructure, log or teardown). They never overwrite a recorded test result.".to_owned(),
        "- `verdict: pass` needs every slice at `exitCode: 0` and `failing: false`.".to_owned(),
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
                        document: "Fixture lane.".into(),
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
                    document: "Fixture lane.".into(),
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
            revision: 1,
            title: "Cut 2: fix #1869 \"quoted\" header".into(),
            scope: "Verify end-to-end".into(),
            report_lane_key: "qa".into(),
            members: vec!["lane-a".into()],
        };
        let brief = build_milestone_qa_brief(&pending, "0123456789abcdef0123456789abcdef01234567");
        let parsed = BriefPolicy::parse(&brief).expect("valid YAML frontmatter");
        assert_eq!(parsed.report_only, Some(true));
        assert_eq!(parsed.report_lane.as_deref(), Some("qa"));
    }

    #[test]
    fn milestone_qa_brief_is_self_contained_and_carries_the_slice_schema() {
        let pending = PendingMilestoneQaAdmission {
            project_id: "proj".into(),
            milestone_id: "ms-1".into(),
            revision: 1,
            title: "Cut 2".into(),
            scope: "Verify".into(),
            report_lane_key: "qa".into(),
            members: vec!["lane-a".into()],
        };
        let pin = "0123456789abcdef0123456789abcdef01234567";
        let brief = build_milestone_qa_brief(&pending, pin);
        assert!(
            !brief.contains("milestone-qa.md") && !brief.contains("docs/knowledge"),
            "the brief must not point at a file the repository may not have"
        );
        assert!(brief.contains(&format!("pinSha: \"{pin}\"")));
        for field in [
            "selector", "runKey", "exitCode", "counts", "log", "failing", "faults",
        ] {
            assert!(
                brief.contains(&format!("{field}:")),
                "{field} in the example"
            );
        }
        // The example in the brief is itself a record Nucleus accepts.
        let example_pass = nucleus_core::milestone_qa_evidence_problems(&brief, pin);
        assert_eq!(example_pass, Vec::<String>::new());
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

        let task_id = service
            .state
            .lock()
            .await
            .store
            .milestone(crate::tests::REGISTERED_PROJECT, "ms-fetch")
            .unwrap()
            .unwrap()
            .qa_task_id
            .expect("QA task admitted after fetching origin/main");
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
}
