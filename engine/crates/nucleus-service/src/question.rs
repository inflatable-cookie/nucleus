use nucleus_core::{
    Action, Authority, Command, OperatorDecline, Question, QuestionDelivery, Task, WaitReason,
    profiles::BriefPolicy,
};
use nucleus_hosts::{NoticeAuthorization, NoticeOutcome, NoticeState, T3};
use nucleus_store::TaskRow;

use crate::pass::{DispatchPermit, DispatchTarget};
use crate::{Service, ServiceError, State, event};

pub(super) enum MergeHoldStanding {
    Origin,
    Claim { project: String, occurrence: String },
}

impl MergeHoldStanding {
    pub(super) fn is_current(&self, state: &State, task: &Task, authority: &Authority) -> bool {
        let Authority::Planner { actor } = authority else {
            return false;
        };
        match self {
            Self::Origin => task.identity().origin_thread.as_ref() == Some(actor),
            Self::Claim {
                project,
                occurrence,
            } => {
                state.task_planner_claim(task, actor)
                    == Some((project.as_str(), occurrence.as_str()))
            }
        }
    }
}

impl State {
    fn task_planner_claim<'a>(&'a self, task: &Task, actor: &str) -> Option<(&'a str, &'a str)> {
        let (id, project, _) = self.settings.project_for_task(task.identity())?;
        let claim = project.planner_claim.as_ref()?;
        (claim.thread == actor && self.live_planner_project(actor) == Some(id))
            .then_some((id, claim.occurrence.as_str()))
    }
}

impl Service {
    pub(super) fn planner_routes_changed(&self, state: &mut State) {
        self.project_wakes().routes_changed(state);
    }

    pub(super) async fn planner_notice_target(
        &self,
        task: &Task,
    ) -> Result<Option<String>, ServiceError> {
        self.state
            .lock()
            .await
            .planner_notice_waiters
            .insert(task.identity().id.clone());
        self.responsible_planner(task).await
    }

    /// Check the recipient and dispatch gate before recording a send intent.
    pub(super) async fn prepare_planner_notice(
        &self,
        row: &TaskRow,
        attempt: &QuestionDelivery,
    ) -> Result<Option<(NoticeAuthorization, DispatchPermit<'_>)>, ServiceError> {
        let Some(authorization) = self.host.authorize_notice(attempt).await? else {
            return Ok(None);
        };
        let target = DispatchTarget::Planner(&authorization);
        let Some(permit) = self.dispatch_gate(&row.task, target).await? else {
            return Ok(None);
        };
        Ok(Some((authorization, permit)))
    }

    pub(super) async fn notify_question(&self, row: &TaskRow) -> Result<Action, ServiceError> {
        let wait = Action::Wait(WaitReason::Question);
        let route = self.project_for(row.task.identity()).await?;
        if route.slots.is_none() {
            return Ok(wait);
        }
        match (row.task.operator_question(), row.task.operator_decline()) {
            (Some(_), None) => return Box::pin(self.operator_decision(row)).await,
            (_, Some(OperatorDecline::Notified)) => return Ok(wait),
            _ => {}
        }
        Box::pin(self.notify_planner(row)).await
    }

    async fn notify_planner(&self, row: &TaskRow) -> Result<Action, ServiceError> {
        let wait = Action::Wait(WaitReason::Question);
        let mut pending_attempt = None;
        if let Some(delivery) = row.task.question_delivery() {
            let observation = self.host.observe_notice(delivery).await?;
            match observation.state {
                NoticeState::Started => {
                    let mut updated = row.task.clone();
                    if updated.notify_operator_decline() {
                        let _fence = self.effect(row).await?;
                        self.save(row, updated, &event("operator_decline_notified"))
                            .await?;
                    }
                    return Ok(wait);
                }
                NoticeState::Undelivered | NoticeState::Gone => {}
                NoticeState::Absent if delivery.last_send_at_ms.is_none() => {
                    if self.check_registered_planner(&delivery.thread).await? {
                        pending_attempt = Some(delivery.clone());
                    }
                }
                // None of these states authorizes another write for the recorded send.
                NoticeState::Absent | NoticeState::Queued => return Ok(wait),
            }
        }
        let mut attempt = if let Some(attempt) = pending_attempt {
            attempt
        } else {
            let Some(thread) = self.planner_notice_target(&row.task).await? else {
                return Ok(wait);
            };
            let question = row.task.question().ok_or(ServiceError::Input)?;
            let command = format!("task-{}-question-{}", row.task.identity().id, row.version);
            let text = if row.task.operator_decline().is_some() {
                decline_notice(row, question)
            } else {
                notice_text(
                    row.reference().as_ref(),
                    question,
                    row.task.threads().last_provider_limit.as_deref(),
                )
            };
            T3::prepare_notice(thread, command, &text)?
        };
        let _fence = self.effect(row).await?;
        let Some((authorization, _permit)) = self.prepare_planner_notice(row, &attempt).await?
        else {
            return Ok(wait);
        };
        let dispatch = authorization.record(&mut attempt)?;
        let command = attempt.command.clone();
        let mut updated = row.task.clone();
        if !updated.bind_question_delivery(attempt) {
            return Err(ServiceError::Input);
        }
        let sent = self.save(row, updated, &event("question_delivery")).await?;
        let result = self
            .send_notice_preserving_snooze(Some(&row.task.identity().id), dispatch)
            .await;
        let not_sent = match &result {
            Ok(NoticeOutcome::NotSent(error)) => Some(*error),
            _ => None,
        };
        if not_sent.is_some() || matches!(result, Ok(NoticeOutcome::Rejected)) {
            let mut pending = sent.task.clone();
            if !pending.clear_question_delivery(&command) {
                return Err(ServiceError::Input);
            }
            let mut audit = event(if not_sent.is_some() {
                "question_delivery_not_sent"
            } else {
                "question_delivery_rejected"
            });
            audit.detail = serde_json::json!({"command":command}).to_string();
            self.save(&sent, pending, &audit).await?;
        }
        if let Some(error) = not_sent {
            return Err(error.into());
        }
        result?;
        Ok(wait)
    }

    /// Whether this planner is the task's origin thread, or the live planner of
    /// its project that [`Self::responsible_planner`] resolves to.
    pub(super) async fn is_task_planner(
        &self,
        task: &Task,
        actor: &str,
    ) -> Result<bool, ServiceError> {
        if task.identity().origin_thread.as_deref() == Some(actor) {
            return Ok(true);
        }
        let state = self.state.lock().await;
        let eligible = state
            .settings
            .project_for_task(task.identity())
            .is_some_and(|(id, _, _)| state.live_planner_project(actor) == Some(id));
        drop(state);
        Ok(eligible && self.responsible_planner(task).await?.as_deref() == Some(actor))
    }

    /// Resolve additional standing for a planner-owned merge hold. Claim
    /// evidence must be checked under the state lock before a command commits.
    pub(super) async fn merge_hold_standing(
        &self,
        task: &Task,
        command: &Command,
        authority: &Authority,
    ) -> Result<Option<MergeHoldStanding>, ServiceError> {
        let Authority::Planner { actor } = authority else {
            return Ok(None);
        };
        if !task.merge_hold_needs_task_planner(authority) {
            return Ok(None);
        }
        let changes_hold = match command {
            Command::Release => task.hold().is_none(),
            Command::Amend(text) => {
                let before = BriefPolicy::parse(&task.brief().text).unwrap_or_default();
                before
                    .amended(text)
                    .is_ok_and(|after| before.merge_hold_reason() != after.merge_hold_reason())
            }
            _ => false,
        };
        if !changes_hold {
            return Ok(None);
        }
        if task.identity().origin_thread.as_ref() == Some(actor) {
            return Ok(Some(MergeHoldStanding::Origin));
        }
        let claim =
            self.state
                .lock()
                .await
                .task_planner_claim(task, actor)
                .map(|(project, occurrence)| MergeHoldStanding::Claim {
                    project: project.to_owned(),
                    occurrence: occurrence.to_owned(),
                });
        if claim.is_some() && self.responsible_planner(task).await?.as_ref() == Some(actor) {
            Ok(claim)
        } else {
            Ok(None)
        }
    }

    /// The task's routable origin, then the project's claimed planner, then
    /// other registered planners in verification order.
    pub(super) async fn responsible_planner(
        &self,
        task: &Task,
    ) -> Result<Option<String>, ServiceError> {
        let route = self.project_for(task.identity()).await?;
        if let Some(origin) = &task.identity().origin_thread
            && !crate::web::mcp_tokens::is_mcp_actor(origin)
            && self.host.planner_routable(origin).await?
        {
            return Ok(Some(origin.clone()));
        }
        self.project_planner_for(&route.project_id, false).await
    }

    pub(super) async fn project_planner_for(
        &self,
        project: &str,
        archived: bool,
    ) -> Result<Option<String>, ServiceError> {
        let candidates = {
            let state = self.state.lock().await;
            let mut candidates = if archived {
                state.registered_planner_candidates(project)
            } else {
                state.planner_candidates_for(project)
            };
            let claimed = state
                .settings
                .projects
                .as_ref()
                .and_then(|registry| registry.projects.get(project))
                .and_then(|project| project.planner_claim.as_ref());
            candidates.sort_by_key(|id| claimed.is_none_or(|claim| claim.thread != *id));
            candidates
        };
        for actor in candidates {
            let verified = if archived {
                self.host.planner_routable(&actor).await?
                    && self.check_cleanup_planner(&actor).await?
            } else {
                self.check_registered_planner(&actor).await?
            };
            let state = self.state.lock().await;
            let current = if archived {
                state.registered_planner_project(&actor)
            } else {
                state.live_planner_project(&actor)
            };
            if verified && current == Some(project) {
                return Ok(Some(actor));
            }
        }
        Ok(None)
    }
}

fn decline_notice(row: &TaskRow, question: &Question) -> String {
    let decliner = row.task.operator_decline_planner().map_or_else(
        || "The operator".into(),
        |thread| format!("Planner {thread}, acting on the operator's instruction,"),
    );
    let decision = match question {
        Question::Repair(nucleus_core::Repair::MergeReceiptContradicted) => {
            "chose not to resend the merge whose receipt conflicted with readback"
        }
        Question::Repair(nucleus_core::Repair::MergeUnanswered) => {
            "chose not to resend the unanswered merge"
        }
        _ => "declined to accept the external merge",
    };
    format!(
        "{decliner} {decision} for {}. Move or cancel the task.",
        row.reference()
    )
}

fn notice_text(reference: &str, question: &Question, limit: Option<&str>) -> String {
    let request = match question {
        Question::DirtyReview { paths, recovery } => format!(
            "DirtyReview: preserve or clean the checkout changes, then use `{recovery}` to start a fresh review.\n\nDirty paths (Git status):\n{paths}"
        ),
        Question::Work { prompt, options } if !options.is_empty() => {
            format!("{prompt}\n\nOptions\n- {}", options.join("\n- "))
        }
        Question::Work { prompt, .. } => prompt.clone(),
        Question::BatchExceptions { head, prompt } => format!(
            "{prompt}\n- Proceed with exceptions using `nucleus answer {reference} accept {head} REASON`.\n- Retry failed items once with `nucleus answer {reference} work TEXT`."
        ),
        Question::Retry { role } => limit.map_or_else(
            || format!("The {role:?} stopped three times. Decide whether to retry."),
            |cause| format!("{cause} The role reached its attempt limit. Decide whether to retry."),
        ),
        Question::Accept { head } => format!(
            "The PR was merged externally. Decide whether to accept closeout at commit {head}."
        ),
        Question::Allowance { used_ms, limit_ms } => {
            format!(
                "The task has used {} of {} allowance minutes. Extend its allowance under approve-by-default policy with `nucleus answer {reference} extend`.",
                used_ms / 60_000,
                limit_ms / 60_000
            )
        }
        Question::Repair(repair) => {
            format!("The task needs a decision about the PR or checkout ({repair:?}).")
        }
    };
    format!("Task {reference} needs input.\n\n{request}\n\nAnswer through Nucleus.")
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::Path;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use crate::tests::native_fixture;
    use nucleus_core::{Entry, Host, Identity, Observed, Report, RunState};
    use nucleus_forge::GitHub;
    use nucleus_hosts::HostError;
    use serde_json::{Value, json};

    use super::*;

    #[tokio::test]
    async fn shell_enrichment_preserves_the_authoritative_native_fixture_binding() {
        let (_home, mut service) =
            crate::tests::fixture(GitHub::new("unused-test-forge").expect("forge"));
        let retargeted = Arc::new(AtomicBool::new(false));
        let changed = Arc::clone(&retargeted);
        let checkout = service.fixture().checkout.clone();
        let project = service.fixture().host_project.clone();
        let (host, server) = native_fixture(move |request| {
            assert_eq!(request["tag"], "orchestration.subscribeShell");
            let root = if changed.load(Ordering::Relaxed) {
                "/synthetic/other-project"
            } else {
                checkout.to_str().expect("fixture root")
            };
            json!([
                {"_tag":"Chunk","requestId":request["id"],"values":[
                    {"kind":"snapshot","snapshot":{"projects":[{"id":project,"workspaceRoot":root}]}},
                    {"kind":"snapshot","resolvedRepositoryIdentityRoots":[checkout],"snapshot":{
                        "projects":[{"id":project,"workspaceRoot":checkout,"repositoryIdentity":null}],"threads":[]
                    }}
                ]},
                {"_tag":"Chunk","requestId":request["id"],"values":[{"kind":"synchronized"}]}
            ])
        })
        .await;
        service.host = host;
        service
            .check_project()
            .await
            .expect("exact fixture binding");
        retargeted.store(true, Ordering::Relaxed);
        assert!(matches!(
            service.check_project().await,
            Err(ServiceError::Host(HostError::Binding(_)))
        ));
        server.abort();
    }

    async fn register_planners(service: &Service, names: &[&str]) {
        let current = service.settings.read::<nucleus_store::Projects>().unwrap();
        let (updated, _) = service
            .settings
            .edit(
                &current.revision,
                |projects: &mut nucleus_store::Projects| {
                    projects
                        .projects
                        .get_mut("fixture-product")
                        .unwrap()
                        .repositories[0]
                        .planner_threads = names.iter().map(|name| (*name).to_owned()).collect();
                    Ok(())
                },
            )
            .unwrap();
        service.state.lock().await.settings.projects = Some(updated.value);
        let project = service.fixture();
        service.host.fixture_project_shell(
            &json!({
                "projects":[{"id":project.host_project,"workspaceRoot":project.checkout}],
                "threads":[]
            }),
            "fixture-acp",
        );
    }

    #[tokio::test]
    async fn exact_origin_wins_and_an_unreadable_registered_planner_is_not_skipped() {
        for (origin, strongest, expected) in [
            ("origin", "planner-old", Some("origin")),
            ("gone", "planner-old", Some("planner-old")),
            ("gone", "unverified", None),
            ("gone", "mismatch", None),
        ] {
            let (_home, mut service) =
                crate::tests::fixture(GitHub::new("unused-test-forge").expect("forge"));
            let checkout = service.fixture().checkout.clone();
            let (host, server) =
                native_fixture(move |request| snapshot_reply(request, strongest, &checkout)).await;
            service.host = host;
            register_planners(&service, &[strongest]).await;
            service.set_fixture_acp_provider("fixture-acp");
            let task = Task::new(
                Identity {
                    id: "notice".into(),
                    reference: "fixture".into(),
                    repository: service.fixture().repository.clone(),
                    base: service.fixture().base.clone(),
                    entry: Entry::Brief,
                    origin_thread: Some(origin.into()),
                },
                "fixture brief".into(),
                None,
            );
            let result = service.responsible_planner(&task).await;
            if let Some(expected) = expected {
                assert_eq!(result.expect("exact routing").as_deref(), Some(expected));
            } else {
                assert!(matches!(
                    result,
                    Err(ServiceError::Host(
                        HostError::Uncertain | HostError::Binding(_)
                    ))
                ));
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_project_thread_which_never_enrolled_is_not_a_planner() {
        let (_home, mut service) =
            crate::tests::fixture(GitHub::new("unused-test-forge").expect("forge"));
        let checkout = service.fixture().checkout;
        let (host, server) =
            native_fixture(move |request| snapshot_reply(request, "planner", &checkout)).await;
        service.host = host;
        register_planners(&service, &[]).await;
        let row = seed_question_from(&service, Some("gone")).await;
        assert_eq!(service.responsible_planner(&row.task).await.unwrap(), None);
        service.notify_question(&row).await.unwrap();
        assert_eq!(service.task("notice").await.unwrap(), row);
        server.abort();
    }

    #[tokio::test]
    async fn a_rejected_notice_rebinds_and_unknown_delivery_keeps_its_id() {
        let (_home, mut service) =
            crate::tests::fixture(GitHub::new("unused-test-forge").expect("forge"));
        let received = Arc::new(Mutex::new(Vec::new()));
        let native = Arc::clone(&received);
        let checkout = service.fixture().checkout.clone();
        let (host, server) = native_fixture(move |request| {
            if request["tag"] != "orchestration.dispatchCommand" {
                return snapshot_reply(request, "planner", &checkout);
            }
            let command = request["payload"]["commandId"].as_str().expect("command ID");
            let mut sent = native.lock().expect("notice trace");
            sent.push(command.to_owned());
            let name = if sent.len() == 1 { "OrchestratorCommandPreviouslyRejectedError" } else { "UnknownError" };
            json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Failure","cause":[
                {"_tag":"Fail","error":{
                    "_tag":"OrchestrationV2DispatchCommandError", "commandId":command,
                    "commandType":"message.dispatch", "cause":{
                        "name":name, "message":format!("Command {command} was previously rejected: fixture")
                    }
                }}
            ]}})
        }).await;
        service.host = host;
        register_planners(&service, &["planner"]).await;
        let first = seed_question(&service).await;
        service
            .notify_question(&first)
            .await
            .expect("durable rejection settles");
        let fresh = service.task("notice").await.expect("question still open");
        assert!(fresh.task.question_delivery().is_none());
        assert!(fresh.task.question().is_some());
        assert!(matches!(
            service.notify_question(&fresh).await,
            Err(ServiceError::Host(HostError::Uncertain))
        ));
        let bound = service.task("notice").await.expect("uncertain delivery");
        let id = &bound
            .task
            .question_delivery()
            .expect("frozen binding")
            .command;
        service
            .notify_question(&bound)
            .await
            .expect("wait for reply window");
        let sent = received.lock().expect("native sends");
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0], sent[1]);
        assert_eq!(sent[1], *id);
        server.abort();
    }

    #[tokio::test]
    async fn a_notice_cannot_send_or_unsettle_outside_the_task_project() {
        let (_home, mut service) =
            crate::tests::fixture(GitHub::new("unused-test-forge").expect("forge"));
        service.set_fixture_acp_provider("fixture-acp");
        let checkout = service.fixture().checkout.clone();
        let (host, server) =
            native_fixture(move |request| snapshot_reply(request, "outside", &checkout)).await;
        service.host = host;
        register_planners(&service, &["outside"]).await;
        let row = seed_question(&service).await;
        assert!(matches!(
            service.notify_question(&row).await,
            Ok(Action::Wait(WaitReason::Question))
        ));
        assert!(
            !service
                .host
                .host_calls()
                .contains_key("orchestration.dispatchCommand")
        );
        assert_eq!(
            service.task("notice").await.expect("no dispatch recorded"),
            row
        );
        server.abort();
    }

    async fn seed_question(service: &Service) -> TaskRow {
        seed_question_from(service, None).await
    }

    pub(crate) async fn seed_question_from(service: &Service, origin: Option<&str>) -> TaskRow {
        let (reserved, credential, mut observation) =
            crate::tests::reservation("notice", Entry::Brief, &service.fixture().start);
        let (mut task, credential) = if let Some(origin) = origin {
            let mut identity = reserved.identity().clone();
            identity.origin_thread = Some(origin.into());
            let mut task = Task::new(identity, reserved.brief().text.clone(), None);
            assert_eq!(
                task.reconcile(&observation),
                Action::Advance(nucleus_core::Phase::Working)
            );
            let launch = reserved.run().unwrap().launch();
            let credential = task
                .reserve_grouped_launch(
                    &observation,
                    nucleus_core::LaunchInputs {
                        thread: launch.thread.clone(),
                        started_at: launch.started_at,
                        input: launch.input.clone(),
                        scratch: launch.scratch.clone(),
                    },
                    &[3; 32],
                    None,
                    "fixture-group".into(),
                )
                .unwrap();
            (task, credential)
        } else {
            (reserved, credential)
        };
        let instance = task.run().expect("worker").launch().instance.clone();
        task.record_report(
            &instance,
            credential.as_bytes(),
            Report::Question {
                prompt: "Choose the greeting".into(),
                options: Vec::new(),
            },
        )
        .expect("authenticated question");
        observation.host = Observed::Known(Host::Current {
            instance,
            state: RunState::Ended,
        });
        assert!(matches!(task.reconcile(&observation), Action::Ask(_)));
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .expect("seed question");
        service.task("notice").await.expect("first row")
    }

    #[tokio::test]
    async fn delivered_question_rebinds_when_its_planner_is_gone() {
        let (_home, mut service) = crate::tests::fixture(GitHub::new("unused-test-forge").unwrap());
        let checkout = service.fixture().checkout.clone();
        let gone = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let gone_flag = Arc::clone(&gone);
        let sent_log = Arc::clone(&sent);
        let (host, server) = native_fixture(move |request| match request["tag"].as_str() {
            Some("orchestration.subscribeShell") => {
                let threads = if gone_flag.load(Ordering::Relaxed) {
                    json!([shell("planner-b", "2026-11-02T00:00:00.000Z")])
                } else {
                    json!([
                        shell("planner-a", "2026-11-02T00:00:00.000Z"),
                        shell("planner-b", "2026-11-01T00:00:00.000Z")
                    ])
                };
                json!({"_tag":"Chunk","requestId":request["id"],"values":[
                    {"kind":"snapshot","snapshotSequence":1,"snapshot":{
                        "projects":[{"id":"local-fixture","workspaceRoot":checkout}],
                        "threads": threads
                    }},
                    {"kind":"synchronized"}
                ]})
            }
            Some("orchestration.subscribeThread") => {
                let id = request["payload"]["threadId"].as_str().unwrap();
                let archived = id == "planner-a" && gone_flag.load(Ordering::Relaxed);
                let delivered = sent_log
                    .lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|send| send["threadId"] == id)
                    .cloned();
                let (messages, runs) = match delivered {
                    Some(record) => {
                        let msg = record["messageId"].clone();
                        (
                            json!([{"id": msg, "runId": "run-1"}]),
                            json!([{"id": "run-1", "userMessageId": msg, "status": "running", "startedAt": "2026-11-24T10:00:00Z"}]),
                        )
                    }
                    None => (json!([]), json!([])),
                };
                json!({"_tag":"Chunk","requestId":request["id"],"values":[
                    {"kind":"snapshot","snapshotSequence":2,"projection":{
                        "thread":{
                            "id": id,
                            "projectId": "local-fixture",
                            "archivedAt": archived.then_some("2026-11-24T11:00:00Z")
                        },
                        "messages": messages,
                        "runs": runs
                    }},
                    {"kind":"synchronized"}
                ]})
            }
            Some("orchestration.dispatchCommand") => {
                sent_log.lock().unwrap().push(request["payload"].clone());
                json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Success","value":{"sequence":3}}})
            }
            other => panic!("unexpected request: {other:?}"),
        })
        .await;
        service.host = host;
        register_planners(&service, &["planner-b", "planner-a"]).await;

        let row = seed_question(&service).await;
        service.notify_question(&row).await.unwrap();
        let bound = service.task("notice").await.unwrap();
        assert_eq!(bound.task.question_delivery().unwrap().thread, "planner-a");

        // While planner-a is alive and started, no second send occurs.
        service.notify_question(&bound).await.unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);

        // Once planner-a is archived, the question rebinds to planner-b.
        gone.store(true, Ordering::Relaxed);
        let archived = json!({"kind":"thread.updated", "sequence":17, "thread":{
            "id":"planner-a", "projectId":"local-fixture", "archivedAt":"2026-11-24T11:00:00Z"
        }});
        service.host.fixture_shell_delta(&archived);
        service
            .wake_from_host(nucleus_hosts::ThreadHint::fixture(&archived).unwrap())
            .await;
        service.notify_question(&bound).await.unwrap();
        let rebound = service.task("notice").await.unwrap();
        assert_eq!(
            rebound.task.question_delivery().unwrap().thread,
            "planner-b"
        );
        let sends = sent.lock().unwrap();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0]["threadId"], "planner-a");
        assert_eq!(sends[1]["threadId"], "planner-b");
        assert_ne!(sends[0]["commandId"], sends[1]["commandId"]);
        server.abort();
    }

    #[tokio::test]
    async fn unsent_question_delivery_resends_only_when_no_send_was_attempted() {
        for (bound, attempted) in [
            ("planner-a", false),
            ("planner-a", true),
            ("unregistered", false),
        ] {
            let (_home, mut service) =
                crate::tests::fixture(GitHub::new("unused-test-forge").unwrap());
            let checkout = service.fixture().checkout.clone();
            let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
            let sent_log = Arc::clone(&sent);
            let (host, server) = native_fixture(move |request| match request["tag"].as_str() {
                Some("orchestration.subscribeThread") => {
                    let id = request["payload"]["threadId"].as_str().unwrap();
                    json!({"_tag":"Chunk","requestId":request["id"],"values":[
                        {"kind":"snapshot","snapshotSequence":2,"projection":{
                            "thread":{"id": id, "projectId": "local-fixture"},
                            "messages": [],
                            "runs": []
                        }},
                        {"kind":"synchronized"}
                    ]})
                }
                Some("orchestration.subscribeShell") => {
                    json!({"_tag":"Chunk","requestId":request["id"],"values":[
                        {"kind":"snapshot","snapshotSequence":1,"snapshot":{
                            "projects":[{"id":"local-fixture","workspaceRoot":checkout}],
                            "threads":[shell("planner-a", "2026-11-02T00:00:00.000Z")]
                        }},
                        {"kind":"synchronized"}
                    ]})
                }
                Some("orchestration.dispatchCommand") => {
                    sent_log.lock().unwrap().push(request["payload"].clone());
                    json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Success","value":{"sequence":3}}})
                }
                other => panic!("unexpected request: {other:?}"),
            })
            .await;
            service.host = host;
            register_planners(&service, &["planner-a"]).await;

            let row = seed_question(&service).await;
            let mut delivery =
                T3::prepare_notice(bound.into(), "saved-before-send".into(), "Please decide")
                    .unwrap();
            if attempted {
                delivery.last_send_at_ms = Some(1_000);
            }
            let mut updated = row.task.clone();
            assert!(updated.bind_question_delivery(delivery));
            let saved = service
                .save(&row, updated, &event("seed_delivery"))
                .await
                .unwrap();

            service.notify_question(&saved).await.unwrap();
            let sends = sent.lock().unwrap().clone();
            if attempted {
                // Uncertain delivery (last_send_at_ms set, message absent) must never resend.
                assert!(sends.is_empty());
            } else if bound != "planner-a" {
                // A recorded recipient the project no longer registers gets nothing.
                assert_eq!(sends.len(), 1);
                assert_eq!(sends[0]["threadId"], "planner-a");
                assert_ne!(sends[0]["commandId"], "saved-before-send");
            } else {
                // Unsent delivery (last_send_at_ms None, message absent) sends the recorded command.
                assert_eq!(sends.len(), 1);
                assert_eq!(sends[0]["commandId"], "saved-before-send");
                let after = service.task("notice").await.unwrap();
                assert!(
                    after
                        .task
                        .question_delivery()
                        .unwrap()
                        .last_send_at_ms
                        .is_some()
                );
            }
            server.abort();
        }
    }

    async fn prime_then_503_host(
        thread: &str,
        checkout: &Path,
    ) -> (T3, tokio::task::JoinHandle<()>) {
        let reject = Arc::new(AtomicBool::new(false));
        let thread_id = thread.to_owned();
        let (host, server) =
            crate::tests::native_fixture_with_ticket_gate(Arc::clone(&reject), move |req| {
                assert_eq!(req["tag"], "orchestration.subscribeThread");
                json!({
                    "_tag":"Chunk","requestId":req["id"],"values":[
                        {"kind":"snapshot","snapshotSequence":2,"projection":{
                            "thread":{"id":thread_id,"projectId":"local-fixture","updatedAt":"2026-11-24T10:00:00Z"},
                            "messages":[],"runs":[]
                        }},
                        {"kind":"synchronized"}
                    ]
                })
            })
            .await;
        host.fixture_held_shell(&json!({
            "kind":"snapshot","snapshot":{
                "snapshotSequence":2,
                "projects":[{"id":"local-fixture","workspaceRoot":checkout}],
                "threads":[{
                    "id":thread,"projectId":"local-fixture",
                    "updatedAt":"2026-11-24T10:00:00Z","archivedAt":null,"deletedAt":null
                }]
            }
        }));
        let probe = T3::prepare_notice(thread.into(), "probe".into(), "probe").unwrap();
        let _ = host.observe_notice(&probe).await.unwrap();
        reject.store(true, Ordering::Relaxed);
        host.fixture_disconnect();
        (host, server)
    }

    #[tokio::test]
    async fn uncertain_drop_after_send_keeps_question_bound_while_not_sent_clears_it() {
        // Part 1: pre-send 503 returns NotSent(Unavailable), clears question_delivery and audits it.
        let (_home, mut service) = crate::tests::fixture(GitHub::new("unused-test-forge").unwrap());
        let checkout = service.fixture().checkout.clone();
        let (host, server) = prime_then_503_host("planner-a", &checkout).await;
        service.host = host;

        let row = seed_question_from(&service, Some("planner-a")).await;
        let err = service.notify_question(&row).await.unwrap_err();
        assert!(matches!(err, ServiceError::Host(HostError::Unavailable)));
        let cleared = service.task("notice").await.unwrap();
        assert_eq!(cleared.task.question_delivery(), None);
        let history = service.history("notice", None, 20).await.unwrap();
        assert!(
            history
                .iter()
                .any(|entry| entry.content.kind == "question_delivery_not_sent")
        );
        server.abort();

        // Part 2: post-send drop after receiving dispatchCommand keeps question_delivery bound.
        let (_home, mut service) = crate::tests::fixture(GitHub::new("unused-test-forge").unwrap());
        let checkout = service.fixture().checkout.clone();
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sent_log = Arc::clone(&sent);
        let (host, server) = native_fixture(move |request| match request["tag"].as_str() {
            Some("orchestration.subscribeShell") => json!({
                "_tag":"Chunk","requestId":request["id"],"values":[
                    {"kind":"snapshot","snapshotSequence":1,"snapshot":{
                        "projects":[{"id":"local-fixture","workspaceRoot":checkout}],
                        "threads":[shell("planner-a", "2026-11-02T00:00:00.000Z")]
                    }},
                    {"kind":"synchronized"}
                ]
            }),
            Some("orchestration.subscribeThread") => json!({
                "_tag":"Chunk","requestId":request["id"],"values":[
                    {"kind":"snapshot","snapshotSequence":2,"projection":{
                        "thread":{"id":"planner-a","projectId":"local-fixture"},
                        "messages":[],"runs":[]
                    }},
                    {"kind":"synchronized"}
                ]
            }),
            Some("orchestration.dispatchCommand") => {
                sent_log.lock().unwrap().push(request["payload"].clone());
                Value::Null
            }
            other => panic!("unexpected request: {other:?}"),
        })
        .await;
        service.host = host;
        service.host.fixture_project_shell(
            &json!({
                "projects":[{"id":"local-fixture", "workspaceRoot":service.fixture().checkout}],
                "threads":[shell("planner-a", "2026-11-02T00:00:00.000Z")]
            }),
            "fixture-acp",
        );

        let row = seed_question_from(&service, Some("planner-a")).await;
        let err = service.notify_question(&row).await.unwrap_err();
        assert!(matches!(err, ServiceError::Host(HostError::Unavailable)));
        let after = service.task("notice").await.unwrap();
        let delivery = after
            .task
            .question_delivery()
            .expect("uncertain delivery stays bound");
        assert!(delivery.last_send_at_ms.is_some());
        assert_eq!(sent.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn quiet_role_notices_are_once_per_progress_and_survive_a_cold_read_model() {
        let (home, mut service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let checkout = service.fixture().checkout.clone();
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let log = Arc::clone(&sent);
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let request_log = Arc::clone(&requests);
        let (host, server) = native_fixture(move |request| {
            request_log.lock().unwrap().push(request.clone());
            if request["tag"] == "orchestration.dispatchCommand" {
                log.lock().unwrap().push(request["payload"].clone());
                json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Success","value":{"sequence":3}}})
            } else {
                snapshot_reply(request, "planner", &checkout)
            }
        }).await;
        service.host = host;
        register_planners(&service, &["planner"]).await;
        service.set_fixture_acp_provider("fixture-acp");
        let old = crate::now_ms() - 7_200_000;
        let (mut task, _, _) = crate::tests::reservation_at(
            "quiet-notice",
            Entry::Brief,
            &service.fixture().start,
            old,
        );
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, old).unwrap();
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        let row = service.task("quiet-notice").await.unwrap();
        let observed = Observed::Known(Host::Current {
            instance,
            state: RunState::Running,
        });
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        let host = service.host.clone();
        drop(service);
        let settings = crate::SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
        let service = Service::open_projects(
            settings.lock_profile().unwrap(),
            "fixture-acp".into(),
            host,
            GitHub::new("fixture").unwrap(),
            "127.0.0.1:9".parse().unwrap(),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(crate::now_ms()))
            .await
            .unwrap();
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old + 1_000))
            .await
            .unwrap();
        {
            let sends = sent.lock().unwrap();
            assert_eq!(sends.len(), 2);
            let wire = sends[0].to_string();
            assert!(wire.contains("quiet-notice"));
            assert!(wire.contains("Synthetic change"));
            assert!(wire.contains("worker"));
            assert!(wire.contains("unknown"));
            assert!(wire.contains("120 minutes"));
            assert!(wire.contains("nucleus move quiet-notice working"));
            assert!(sends.iter().all(|send| send["type"] == "message.dispatch"));
        }
        assert_eq!(service.task("quiet-notice").await.unwrap(), row);
        assert!(requests.lock().unwrap().iter().all(|request| {
            matches!(
                request["tag"].as_str(),
                Some("orchestration.subscribeShell" | "orchestration.subscribeThread")
            ) || (request["tag"] == "orchestration.dispatchCommand"
                && request["payload"]["type"] == "message.dispatch")
        }));
        server.abort();
    }

    async fn seed_quiet(service: &Service, id: &str) -> (TaskRow, Observed<Host>, u64) {
        let old = crate::now_ms() - 7_200_000;
        let (mut task, _, _) =
            crate::tests::reservation_at(id, Entry::Brief, &service.fixture().start, old);
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, old).unwrap();
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        let row = service.task(id).await.unwrap();
        (
            row,
            Observed::Known(Host::Current {
                instance,
                state: RunState::Running,
            }),
            old,
        )
    }

    fn quiet_retry_reply(request: &Value, checkout: &Path, log: &Mutex<Vec<Value>>) -> Value {
        if request["tag"] != "orchestration.dispatchCommand" {
            return snapshot_reply(request, "planner", checkout);
        }
        let mut sent = log.lock().unwrap();
        sent.push(request["payload"].clone());
        if sent.len() == 1 {
            let command = request["payload"]["commandId"].as_str().unwrap();
            json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Failure","cause":[
                {"_tag":"Fail","error":{"_tag":"OrchestrationV2DispatchCommandError", "commandId":command,
                "commandType":"message.dispatch", "cause":{"name":"OrchestratorCommandPreviouslyRejectedError", "message":format!("Command {command} was previously rejected: fixture.")}}}
            ]}})
        } else {
            json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Success","value":{"sequence":3}}})
        }
    }

    #[tokio::test]
    async fn quiet_notice_retries_no_route_and_rejection_without_per_pass_sends() {
        let (home, mut service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let checkout = service.fixture().checkout.clone();
        let sends = Arc::new(Mutex::new(Vec::<Value>::new()));
        let log = Arc::clone(&sends);
        let (host, server) =
            native_fixture(move |request| quiet_retry_reply(request, &checkout, &log)).await;
        service.host = host;
        register_planners(&service, &[]).await;
        service.set_fixture_acp_provider("fixture-acp");
        let (row, observed, old) = seed_quiet(&service, "quiet-retry").await;
        let task = &row.task;
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        assert!(
            service
                .state
                .lock()
                .await
                .quiet_notices
                .contains_key("quiet-retry")
        );
        register_planners(&service, &["planner"]).await;
        // A normal pass before the deadline does not send, even with a route available.
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        assert!(sends.lock().unwrap().is_empty());
        {
            let mut state = service.state.lock().await;
            service.planner_routes_changed(&mut state);
        }
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        assert_eq!(sends.lock().unwrap().len(), 1);
        let history = service.history("quiet-retry", None, 20).await.unwrap();
        assert!(
            history
                .iter()
                .any(|entry| entry.content.kind == "role_quiet_notice_not_sent")
        );
        let host = service.host.clone();
        drop(service);
        let settings = crate::SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
        let service = Service::open_projects(
            settings.lock_profile().unwrap(),
            "fixture-acp".into(),
            host,
            GitHub::new("fixture").unwrap(),
            "127.0.0.1:9".parse().unwrap(),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        // Restart restores the remaining delay for a proven refusal.
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert!(
            service
                .state
                .lock()
                .await
                .quiet_notices
                .get("quiet-retry")
                .unwrap()
                .due
                > tokio::time::Instant::now() + std::time::Duration::from_mins(4)
        );
        service
            .state
            .lock()
            .await
            .quiet_notices
            .get_mut("quiet-retry")
            .unwrap()
            .due = tokio::time::Instant::now();
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        let sent = sends.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0]["commandId"], sent[1]["commandId"]);
        assert!(
            !service
                .state
                .lock()
                .await
                .quiet_notices
                .contains_key("quiet-retry")
        );
        server.abort();
    }

    #[tokio::test]
    async fn quiet_notice_retries_after_host_error_and_stops_on_progress() {
        let (_home, mut service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let checkout = service.fixture().checkout.clone();
        let failed_read = Arc::new(AtomicBool::new(false));
        let failed = Arc::clone(&failed_read);
        let (host, server) = native_fixture(move |request| {
            if request["tag"] == "orchestration.subscribeThread"
                && request["payload"]["threadId"] == "unverified"
            {
                failed.store(true, Ordering::Relaxed);
            }
            snapshot_reply(request, "unverified", &checkout)
        })
        .await;
        service.host = host;
        register_planners(&service, &["unverified"]).await;
        service.set_fixture_acp_provider("fixture-acp");
        let (row, observed, old) = seed_quiet(&service, "quiet-error").await;
        let task = &row.task;
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(old))
            .await
            .unwrap();
        assert!(failed_read.load(Ordering::Relaxed));
        assert!(
            service
                .state
                .lock()
                .await
                .quiet_notices
                .contains_key("quiet-error")
        );
        assert!(
            !service
                .history("quiet-error", None, 20)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.content.kind == "role_quiet_notified")
        );
        service
            .observe_role_progress(&row, task.run().unwrap(), &observed, Some(crate::now_ms()))
            .await
            .unwrap();
        assert!(
            !service
                .state
                .lock()
                .await
                .quiet_notices
                .contains_key("quiet-error")
        );
        server.abort();
    }

    fn snapshot_reply(req: &Value, strongest: &str, checkout: &Path) -> Value {
        let mut projection = match req["tag"].as_str() {
            Some("orchestration.subscribeShell") => json!({"snapshot": {
                "projects": [{"id":"local-fixture", "workspaceRoot": checkout}],
                "threads": [
                shell(strongest, "2026-11-02T00:00:00.000Z"),
                shell("planner-other", "2026-11-01T00:00:00.000Z"),
                {"id":"task-session","projectId":"local-fixture","updatedAt":"2026-11-03T00:00:00.000Z","providerInstanceId":"fixture-acp"},
                {"id":"role-child","projectId":"local-fixture","updatedAt":"2026-11-03T00:00:00.000Z","parentThreadId":"task-session"}
            ]}}),
            Some("orchestration.subscribeThread") => {
                let id = req["payload"]["threadId"].as_str().expect("exact thread");
                if id == "unverified" {
                    return json!({"_tag":"Exit","requestId":req["id"],"exit":{
                        "_tag":"Failure","cause":[{"_tag":"Fail","error":{"_tag":"ReadUnavailable"}}]
                    }});
                }
                json!({"projection": {"thread": {
                                    "id": if id == "mismatch" { "another-thread" } else { id },
                                    "projectId": if id == "outside" { "other-project" } else { "local-fixture" },
                                    "settledAt": (id == "outside").then_some("2026-11-01T00:00:00.000Z"),
                                    "archivedAt": (id == "gone").then_some("2026-11-01T00:00:00.000Z")
                                }, "messages":[], "runs":[]}})
            }
            _ => panic!("unexpected method"),
        };
        projection["kind"] = json!("snapshot");
        projection["snapshotSequence"] = json!(16);
        json!({
            "_tag": "Chunk", "requestId": req["id"],
            "values": [projection, {"kind":"synchronized"}],
        })
    }

    fn shell(id: &str, time: &str) -> Value {
        json!({"id": id, "projectId": "local-fixture", "updatedAt": time})
    }
}
