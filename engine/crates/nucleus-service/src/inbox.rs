use nucleus_core::{
    Action, Answer, Authority, Command, Forge, Observed, Question, Repair, Task, WaitReason,
};
use nucleus_store::{
    MERGE_RETRY_AUTHORIZED, MergeRetryClearance, MergeRetryQuestion, TaskRow,
    planning::DecisionAnswer,
};
use serde_json::json;

use crate::{Preflight, Service, ServiceError, State, event, native_inbox::DECLINE};

#[cfg(test)]
mod tests;

pub(super) fn reference(row: &TaskRow) -> String {
    row.task
        .identity()
        .reference
        .trim()
        .chars()
        .take(120)
        .collect()
}

/// Which merge-repair question the task is asking the operator, if any.
pub(super) fn merge_retry_question(task: &Task) -> Option<MergeRetryQuestion> {
    match task.question() {
        Some(Question::Repair(Repair::MergeUnanswered)) => {
            Some(MergeRetryQuestion::MergeUnanswered)
        }
        Some(Question::Repair(Repair::MergeReceiptContradicted)) => {
            Some(MergeRetryQuestion::MergeReceiptContradicted)
        }
        _ => None,
    }
}

/// Whether the open question asks the operator about a blocked merge.
pub(super) fn asks_to_merge(task: &Task) -> bool {
    merge_retry_question(task).is_some()
}

pub(super) fn merge_retry_detail(task: &Task) -> Option<serde_json::Value> {
    let question = merge_retry_question(task)?;
    let pr = task.pull_request()?;
    let head = task.operator_question().unwrap_or(&pr.head).clone();
    serde_json::to_value(MergeRetryClearance {
        pull_url: pr.url.clone(),
        head,
        question,
    })
    .ok()
}

fn has_answer_custody(
    state: &State,
    task: &Task,
    forge: &Observed<Forge>,
) -> Result<bool, ServiceError> {
    match (task.question(), forge) {
        (Some(Question::Accept { .. }), Observed::Known(Forge::Merged { pr, .. })) => {
            Ok(task.pull_request() == Some(pr))
        }
        (Some(Question::Repair(repair)), Observed::Known(Forge::Open { pr, .. }))
            if task.pull_request() == Some(pr) =>
        {
            Ok(state
                .store
                .merge_attempts(&task.identity().id, &pr.url, &pr.head)?
                .is_some_and(|attempt| match repair {
                    Repair::MergeReceiptContradicted => attempt.receipt.is_some(),
                    Repair::MergeUnanswered => attempt.unanswered > 0 && attempt.receipt.is_none(),
                    _ => false,
                }))
        }
        _ => Ok(false),
    }
}

impl Service {
    pub(super) const fn uses_operator_inbox(&self) -> bool {
        self.native_inbox.is_some()
    }

    /// Configure the optional native Inbox from the environment.
    /// # Errors
    /// Returns an error if the flag, provider or native Inbox binding is invalid.
    pub fn with_inbox_from_env(mut self) -> Result<Self, ServiceError> {
        self.native_inbox =
            crate::native_inbox::NativeInbox::configured(&self)?.map(std::sync::Arc::new);
        Ok(self)
    }

    pub(super) async fn operator_decision(&self, row: &TaskRow) -> Result<Action, ServiceError> {
        if row.task.operator_question().is_none() || !self.uses_operator_inbox() {
            return Ok(Action::Wait(WaitReason::Question));
        }
        let _fence = self.effect(row).await?;
        self.native_task_decision(row).await
    }

    pub(super) async fn apply_operator_answer(
        &self,
        row: &TaskRow,
        answer: DecisionAnswer,
    ) -> Result<Action, ServiceError> {
        let waiting = Action::Wait(WaitReason::Question);
        let Some(head) = row.task.operator_question() else {
            return Ok(waiting);
        };
        let mut state = self.state.lock().await;
        let id = &row.task.identity().id;
        let current = self.lookup(&state, id)?;
        if current != *row {
            return Ok(waiting);
        }
        let observation = state.command_observation(&current);
        let unanswered_merge = asks_to_merge(&current.task);
        let instructed = answer
            .on_operator_instruction
            .then_some(answer.author.as_str());
        if instructed.is_some() && !has_answer_custody(&state, &current.task, &observation.forge)? {
            return Ok(waiting);
        }
        let mut updated = current.task.clone();
        let authority = Authority::Operator {
            actor: instructed.map_or_else(
                || answer.author.clone(),
                |thread| format!("planner {thread} on the operator's instruction"),
            ),
        };
        let declined = answer.input.option_id == DECLINE;
        let command = if unanswered_merge {
            Answer::Retry
        } else {
            Answer::Accept {
                head: head.clone(),
                // Decline uses the same exact-head preflight and discards the prospective acceptance.
                reason: if declined {
                    "Check the declined head".into()
                } else {
                    answer
                        .relayed
                        .or_else(|| answer.input.note.filter(|note| !note.trim().is_empty()))
                        .unwrap_or_else(|| "Accept merge in Nucleus Inbox".into())
                },
            }
        };
        if !matches!(
            state.preflight(
                &mut updated,
                (&authority, false),
                &observation,
                Command::Answer(command)
            )?,
            Preflight::Ready
        ) {
            return Ok(waiting);
        }
        if declined {
            updated = current.task.clone();
            if !updated.decline_operator_question(head, instructed.map(str::to_owned)) {
                return Ok(waiting);
            }
        }
        let mut audit = event(if declined {
            "operator_declined"
        } else if unanswered_merge {
            MERGE_RETRY_AUTHORIZED
        } else {
            "operator_accepted"
        });
        let mut detail = if !declined && unanswered_merge {
            merge_retry_detail(&current.task)
        } else {
            None
        };
        if let Some(actor) = instructed {
            let entry = detail.get_or_insert_with(|| json!({}));
            if let Some(map) = entry.as_object_mut() {
                map.insert("actor".into(), json!(actor));
                map.insert("head".into(), json!(head));
                map.insert("optionId".into(), json!(answer.input.option_id));
                map.insert("onOperatorInstruction".into(), json!(true));
            }
        }
        if let Some(detail) = detail {
            audit.detail = detail.to_string();
        }
        self.commit(&mut state, row, &updated, &audit, None)?;
        Ok(waiting)
    }
}
