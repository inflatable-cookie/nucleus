//! Native operator forms are a projection of ordinary planning decisions.

mod commands;

use std::{
    collections::{BTreeSet, VecDeque},
    env,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nucleus_core::{
    Action, Authority, Question, Repair, WaitReason,
    acp::{InboxAnswer, InboxChoice, InboxForm, InboxSnapshot, inbox_field},
};
use nucleus_hosts::{HostError, INBOX_THREAD, InboxStep, InboxTarget, T3_RETRY_DELAY};
use nucleus_store::{
    EngineStorage, StoreError, TaskRow,
    planning::{
        Decision, DecisionAnswerInput, DecisionInput, DecisionKind, DecisionOption, DecisionTarget,
        WriteAt,
    },
};
use subtle::ConstantTimeEq;
use tokio::{
    sync::{Notify, watch},
    time::Instant,
};

use crate::{Service, ServiceError, State, now_ms, planning::DecisionAnswerSource};

use self::commands::InboxReply;

const INBOX_DIRECTORY: &str = "acp-inbox";
const ENGINE: &str = "Nucleus";
const ACCEPT: &str = "accept";
pub(super) const DECLINE: &str = "decline";

pub(super) struct NativeInbox {
    credential: [u8; 32],
    pub(super) root: String,
    observed: watch::Sender<Observation>,
    reconcile: Notify,
    replies: Mutex<VecDeque<InboxReply>>,
    preview_session: Mutex<Option<String>>,
    preview_pending: AtomicBool,
}

#[derive(PartialEq, Eq)]
pub(super) enum Observation {
    Unknown,
    Inactive,
    Pinned {
        forms: BTreeSet<String>,
        active_run: Option<String>,
    },
}

/// The dedicated native project root and ACP binding identity for this engine.
#[must_use]
pub fn native_inbox_directory(storage: &EngineStorage) -> PathBuf {
    storage.database().path().join(INBOX_DIRECTORY)
}

impl NativeInbox {
    pub(super) fn configured(service: &Service) -> Result<Option<Self>, ServiceError> {
        let Some(enabled) = env::var_os("NUCLEUS_RUST_NATIVE_INBOX") else {
            return Ok(None);
        };
        match enabled.to_str() {
            Some("0") => return Ok(None),
            Some("1") => {}
            _ => return Err(ServiceError::InboxConfiguration),
        }
        Self::open(service).map(Some)
    }

    pub(super) fn open(service: &Service) -> Result<Self, ServiceError> {
        let storage = service.storage.database();
        storage.ensure_child(Path::new(INBOX_DIRECTORY))?;
        let root = native_inbox_directory(&service.storage);
        let credential = service.ensure_inbox_binding(&root)?;
        Ok(Self {
            credential,
            root: root
                .into_os_string()
                .into_string()
                .map_err(|_| ServiceError::AcpBinding)?,
            observed: watch::channel(Observation::Unknown).0,
            reconcile: Notify::new(),
            replies: Mutex::new(VecDeque::new()),
            preview_session: Mutex::new(None),
            preview_pending: AtomicBool::new(false),
        })
    }

    pub(super) fn unobserved(&self) {
        self.set_observation(Observation::Unknown);
    }

    pub(super) fn wake(&self) {
        self.reconcile.notify_one();
    }

    pub(super) fn host_synchronized(&self, identity: String) {
        let mut session = self.preview_session.lock().expect("preview session");
        if session.as_ref() != Some(&identity) {
            *session = Some(identity);
            self.preview_pending.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn host_stream_ended(&self, result: Result<(), HostError>) {
        if matches!(result, Err(HostError::Unavailable | HostError::Timeout)) {
            let mut session = self.preview_session.lock().expect("preview session");
            *session = None;
            self.preview_pending.store(false, Ordering::Relaxed);
        }
        self.unobserved();
    }

    pub(super) fn changes(&self) -> watch::Receiver<Observation> {
        self.observed.subscribe()
    }

    fn set_observation(&self, snapshot: Observation) {
        self.observed.send_if_modified(|prior| {
            if *prior == snapshot {
                return false;
            }
            *prior = snapshot;
            true
        });
    }
}

impl Service {
    pub(super) fn inbox_health(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.native_inbox.is_some(),
            "observed": self.native_inbox.as_ref().is_some_and(|inbox| matches!(
                &*inbox.observed.borrow(), Observation::Pinned { .. }
            )),
            "threadId": INBOX_THREAD
        })
    }

    pub(super) fn decision_changed(&self) {
        self.decision_changes.send_replace(());
        self.inbox_changed();
    }

    pub(super) fn inbox_changed(&self) {
        if let Some(inbox) = &self.native_inbox {
            self.title_wake.notify_one();
            inbox.observed.send_modify(|_| {});
            inbox.wake();
        }
    }

    pub(super) fn inbox_session(
        &self,
        credential: &[u8; 32],
    ) -> Result<&NativeInbox, ServiceError> {
        let inbox = self
            .native_inbox
            .as_ref()
            .filter(|inbox| bool::from(inbox.credential.ct_eq(credential)))
            .ok_or(ServiceError::AcpUnauthorized)?;
        self.storage.database().verify()?;
        Ok(inbox)
    }

    pub(super) async fn inbox_snapshot(
        &self,
        credential: &[u8; 32],
    ) -> Result<InboxSnapshot, ServiceError> {
        let inbox = self.inbox_session(credential)?;
        let state = self.state.lock().await;
        let observed = inbox.observed.borrow();
        if *observed == Observation::Inactive {
            return Ok(InboxSnapshot {
                pending: Vec::new(),
                replies_ready: false,
                reply_run: None,
            });
        }
        let decisions = pending(&state)?;
        let reply_run = self
            .inbox_reply_run(&observed)
            .filter(|run| {
                inbox
                    .replies
                    .lock()
                    .is_ok_and(|replies| replies.iter().any(|reply| reply.run_id == *run))
            })
            .map(str::to_owned);
        Ok(InboxSnapshot {
            pending: decisions
                .into_iter()
                .map(|decision| {
                    let field = inbox_field(&decision.project_id, &decision.id);
                    let mut question = decision.input.question;
                    if let Some(checkin) = &decision.checkin {
                        if let Some(summary) = &checkin.summary {
                            question.push_str("\n\n");
                            question.push_str(summary);
                        }
                        if let Some(recommendation) = checkin.recommendation {
                            question.push_str("\n\nRecommendation: ");
                            question.push_str(recommendation.label());
                        }
                        question.push_str("\n\nTo redirect, give a direction in Board Inbox or ask the planner to record it.");
                    }
                    InboxForm {
                        offer: matches!(&*observed, Observation::Pinned { forms, .. } if !forms.contains(&field)),
                        field,
                        question,
                        choices: decision
                            .input
                            .options
                            .into_iter()
                            .filter(|option| decision.checkin.is_none() || option.id != "redirect")
                            .map(|option| InboxChoice {
                                id: option.id,
                                label: option.label,
                            })
                            .collect(),
                    }
                })
                .collect(),
            replies_ready: reply_run.is_some(),
            reply_run,
        })
    }

    pub(super) async fn answer_inbox(
        &self,
        credential: &[u8; 32],
        answer: InboxAnswer,
    ) -> Result<(), ServiceError> {
        let inbox = self.inbox_session(credential)?;
        let mut state = self.state.lock().await;
        if !matches!(&*inbox.observed.borrow(), Observation::Pinned { .. }) {
            return Err(ServiceError::InboxUnavailable {
                until: Instant::now() + T3_RETRY_DELAY,
            });
        }
        let decision = pending(&state)?
            .into_iter()
            .find(|decision| inbox_field(&decision.project_id, &decision.id) == answer.field)
            .ok_or(StoreError::PlanningConflict)?;
        let authority = Authority::Operator {
            actor: "operator via T3 Inbox (unattested)".into(),
        };
        self.record_decision_answer(
            &mut state,
            &decision.project_id,
            &decision.id,
            DecisionAnswerInput {
                option_id: answer.option_id,
                answer: None,
                based_on_option_id: None,
                note: None,
            },
            DecisionAnswerSource::Operator(&authority),
        )?;
        Ok(())
    }

    pub(super) async fn watch_inbox(&self) {
        let Some(inbox) = self.native_inbox.as_ref() else {
            return;
        };
        let target = InboxTarget {
            root: &inbox.root,
            provider: self.acp_provider(),
        };
        loop {
            self.host.wait_for_requests().await;
            let retry = match self.reconcile_inbox(inbox, &target).await {
                Ok(()) => None,
                Err(error) => {
                    inbox.unobserved();
                    service_log!("Nucleus Inbox: {error}");
                    Some(match error {
                        ServiceError::Host(HostError::Deferred { until }) => until,
                        _ => Instant::now() + T3_RETRY_DELAY,
                    })
                }
            };
            tokio::select! {
                () = inbox.reconcile.notified() => {}
                () = async {
                    if let Some(until) = retry {
                        tokio::time::sleep_until(until).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
    }

    async fn reconcile_inbox(
        &self,
        inbox: &NativeInbox,
        target: &InboxTarget<'_>,
    ) -> Result<(), ServiceError> {
        self.storage.database().verify()?;
        let fields = {
            let state = self.state.lock().await;
            pending(&state)?
                .into_iter()
                .map(|decision| inbox_field(&decision.project_id, &decision.id))
                .collect()
        };
        match self.host.prepare_inbox(target, &fields).await? {
            InboxStep::Wait => inbox.set_observation(Observation::Inactive),
            InboxStep::Ready {
                forms,
                commands,
                active_run,
            } => {
                inbox.set_observation(Observation::Pinned { forms, active_run });
                self.serve_inbox_commands(inbox, &commands).await?;
            }
            InboxStep::Write(write) => {
                self.storage.database().verify()?;
                self.host.write_inbox(write).await?;
            }
            InboxStep::Wake(write) => {
                self.storage.database().verify()?;
                // ACP can attach before T3 publishes the new turn. It needs the
                // exact pin proof before dispatch, while the Inbox is still idle.
                inbox.set_observation(Observation::Pinned {
                    forms: BTreeSet::new(),
                    active_run: None,
                });
                self.host.write_inbox(write).await?;
                self.serve_inbox_commands(inbox, &[]).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn native_task_decision(&self, row: &TaskRow) -> Result<Action, ServiceError> {
        let waiting = Action::Wait(WaitReason::Question);
        let Some(head) = row.task.operator_question() else {
            return Ok(waiting);
        };
        let target = task_target(row, DecisionKind::Question);
        let decision = {
            let mut state = self.state.lock().await;
            let project = self
                .resolve_project(&state, row.task.identity())?
                .project_id;
            if let Some(decision) = state.store.task_decision(&project, &target)? {
                decision
            } else {
                let reference = super::inbox::reference(row);
                let (question, accept, decline) = match row.task.question() {
                    Some(Question::Repair(Repair::MergeReceiptContradicted)) => {
                        let pr = row.task.pull_request().ok_or(ServiceError::Input)?;
                        let id = &row.task.identity().id;
                        let receipt = state
                            .store
                            .merge_attempts(id, &pr.url, head)?
                            .and_then(|attempts| attempts.receipt)
                            .map_or_else(String::new, |commit| format!(" ({commit})"));
                        let readback = state.store.merge_question_readback(id)?;
                        let readback = readback.as_deref().unwrap_or("shows the PR open");
                        let question = format!(
                            "GitHub returned a merge receipt{receipt} for {reference} at {head}, but readback {readback} at that head. Nucleus won't resend on its own. Check the PR. Send the merge again?"
                        );
                        (question, "Send merge again", "Leave unmerged")
                    }
                    Some(Question::Repair(Repair::MergeUnanswered)) => (
                        format!(
                            "GitHub never answered the merge of {reference} at {head}, and Nucleus won't resend it on its own. Check the PR. Send the merge again?"
                        ),
                        "Send merge again",
                        "Leave unmerged",
                    ),
                    _ => (
                        format!("Accept the external merge for {reference} at {head}?"),
                        "Accept merge",
                        "Decline",
                    ),
                };
                let input = DecisionInput {
                    question,
                    options: vec![
                        DecisionOption {
                            id: ACCEPT.into(),
                            label: accept.into(),
                        },
                        DecisionOption {
                            id: DECLINE.into(),
                            label: decline.into(),
                        },
                    ],
                };
                let decision =
                    state
                        .store
                        .ensure_task_decision(&project, target, input, engine_stamp())?;
                self.decision_changed();
                decision
            }
        };
        let Some(answer) = decision.answer else {
            return Ok(waiting);
        };
        self.apply_operator_answer(row, answer).await
    }

    pub(super) fn retire_native_decision(&self, state: &mut State, row: &TaskRow) {
        if self.native_inbox.is_none() || row.task.operator_question().is_none() {
            return;
        }
        let target = task_target(row, DecisionKind::Question);
        let Ok(route) = self.resolve_project(state, row.task.identity()) else {
            return;
        };
        let project = route.project_id;
        if let Err(error) = state
            .store
            .withdraw_task_decision(&project, &target, engine_stamp())
        {
            // The old row version is already fenced by the shared pending and answer paths.
            service_log!("{}: {error}", row.task.identity().id);
        }
        self.decision_changed();
    }
}

// Close open decisions that an older engine raised and nothing waits for now.
pub(super) fn supersede_obsolete_decisions(
    store: &mut nucleus_store::Store,
    settings: &crate::web::RuntimeSettings,
) -> Result<(), StoreError> {
    for project in settings.planning_projects() {
        // The pending view omits task decisions whose task has since changed.
        for decision in store.decisions(project, false)? {
            if decision.obsolete().is_some() {
                store.supersede_obsolete_decision(project, &decision.id, engine_stamp())?;
            }
        }
    }
    Ok(())
}

/// Whether a pending decision is ready to be presented in the T3 Inbox.
/// Unprepared lane checkpoint check-ins wait for the planner's handoff summary
/// and recommendation before waking the Inbox or counting as ready forms.
fn is_inbox_ready(decision: &Decision) -> bool {
    decision
        .checkin
        .as_ref()
        .is_none_or(|checkin| checkin.summary.is_some() && checkin.recommendation.is_some())
}

pub(super) fn pending(state: &State) -> Result<Vec<Decision>, StoreError> {
    let mut decisions = Vec::new();
    for project in state.settings.planning_projects() {
        decisions.extend(
            state
                .store
                .decisions(project, true)?
                .into_iter()
                .filter(is_inbox_ready),
        );
    }
    Ok(decisions)
}

fn engine_stamp() -> WriteAt<'static> {
    WriteAt {
        actor: ENGINE,
        at_ms: now_ms(),
    }
}

pub(super) fn task_target(row: &TaskRow, kind: DecisionKind) -> DecisionTarget {
    DecisionTarget {
        task_id: row.task.identity().id.clone(),
        task_version: row.version,
        kind,
    }
}

#[cfg(test)]
mod tests;
