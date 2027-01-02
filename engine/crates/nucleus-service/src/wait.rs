//! Wait reasons derived from a step result, and the per-task wait bookkeeping.

use nucleus_core::{Action, Phase, ShortageLink, Task, WaitReason};
use nucleus_forge::ForgeError;
use nucleus_hosts::HostError;
use nucleus_store::{StorageError, StoreError, TaskRow};
use nucleus_work::WorkError;
use tokio::time::Instant;

use crate::{ServiceError, State, TaskWait, WaitDetail, event, now_ms, profiles, titles};

fn base_fix_wait(task: &Task) -> (Option<WaitReason>, Option<WaitDetail>) {
    (
        Some(WaitReason::BaseFixPending),
        base_fix_wait_detail(task).map(WaitDetail::BaseFix),
    )
}

pub(super) fn base_fix_wait_detail(task: &Task) -> Option<String> {
    let wait = task.waiting_on_base_fix()?;
    let short = &wait.base_head.as_str()[..8];
    let base = &task.identity().base;
    Some(match &wait.fix_url {
        Some(url) => format!(
            "Waiting for base fix {url} to land on {base} (broken at {short}): {}",
            wait.summary
        ),
        None => format!(
            "Waiting for a fix to land on {base} (broken at {short}): {}",
            wait.summary
        ),
    })
}

pub(super) fn workspace_cause(result: &Result<Action, ServiceError>) -> String {
    use longhorn_git_workspace::GitFailure;
    let cause = match result {
        Err(error @ ServiceError::CloseoutQuiet) => {
            return format!("{error}. Check the task threads, then use Recheck.");
        }
        Err(error @ ServiceError::CloseoutLeftover(_)) => return format!("{error}."),
        Err(ServiceError::Workspace(WorkError::Git {
            source: GitFailure::NotWorktree { .. },
            ..
        })) => "The task path is occupied and could not be verified as a Git checkout".into(),
        Err(ServiceError::Workspace(WorkError::Git {
            operation, source, ..
        })) => {
            let failure = match source {
                GitFailure::TimedOut { .. } => "timed out",
                GitFailure::Unavailable { .. } => "could not complete",
                _ => "failed",
            };
            format!("{operation} {failure}")
        }
        Err(ServiceError::Workspace(error)) => error.to_string(),
        _ => "The task checkout could not be verified".into(),
    };
    format!("{cause}. Check the checkout. Use Recheck after the repair.")
}

pub(super) fn task_wait(
    row: &TaskRow,
    result: &Result<Action, ServiceError>,
) -> (Option<WaitReason>, Option<WaitDetail>) {
    use WaitReason as Wait;
    let pre_wire = |cause| (Some(Wait::HostUnknown), Some(WaitDetail::BeforeSend(cause)));
    let observation = |wait, cause| (Some(wait), Some(WaitDetail::Observation(cause)));
    match result {
        Err(
            error @ (ServiceError::ArchiveEvidence(_)
            | ServiceError::CheckoutRetained(_)
            | ServiceError::ReportCheckout(_)),
        ) => (
            Some(Wait::Stopping),
            Some(WaitDetail::Blocked(error.to_string())),
        ),
        Err(ServiceError::ParentHoldBackoff { .. }) => observation(
            Wait::HostUnknown,
            "The T3 task turn ended in under a second. The next hold is scheduled automatically.",
        ),
        Ok(Action::Wait(Wait::HostObservationBlocked)) => observation(
            Wait::HostObservationBlocked,
            "The T3 task turn failed. Open the task thread to check, then update the task to retry.",
        ),
        Err(ServiceError::ParentNotSent { .. }) => pre_wire(None),
        Err(error @ ServiceError::ParentDeliveryBlocked(_)) => (
            Some(Wait::HostObservationBlocked),
            Some(WaitDetail::Blocked(error.to_string())),
        ),
        Err(error @ ServiceError::ParentBindingBlocked(_)) => (
            Some(Wait::ParentBindingBlocked),
            Some(WaitDetail::Blocked(error.to_string())),
        ),
        Err(ServiceError::ParentRetry { source, .. }) => (
            Some(Wait::HostUnknown),
            Some(WaitDetail::Observation(match source {
                HostError::ParentHoldRejected => {
                    "T3 rejected the task turn. A new attempt is scheduled."
                }
                HostError::ParentThreadBusy => "Waiting for the T3 task thread to become idle.",
                HostError::ParentShellBehind => {
                    "Waiting for the T3 shell to catch up with the task thread."
                }
                _ => "Waiting for T3 task-turn confirmation.",
            })),
        ),
        Err(ServiceError::Host(error)) => host_wait(row, error),
        Ok(Action::Wait(Wait::HostUnknown)) if row.task.run().is_some_and(unsent) => pre_wire(None),
        Ok(Action::Wait(Wait::HostUnknown))
            if row
                .task
                .run()
                .is_some_and(|run| run.report().is_none() && run.last_send_at_ms().is_some()) =>
        {
            observation(Wait::HostUnknown, "Waiting for delivery confirmation.")
        }
        Err(ServiceError::Workspace(WorkError::Storage(_))) => {
            observation(Wait::WorkspaceUnknown, VOLUME_WAIT)
        }
        Err(error @ ServiceError::CloseoutLeftover(_)) => (
            Some(Wait::WorkspaceUnknown),
            Some(WaitDetail::Blocked(format!("{error}."))),
        ),
        Err(ServiceError::CloseoutQuiet) => observation(
            Wait::WorkspaceUnknown,
            "Waiting for T3 to show all task threads are idle.",
        ),
        Err(ServiceError::Workspace(_)) => (Some(Wait::WorkspaceUnknown), None),
        Err(ServiceError::ReviewPublication(error)) => {
            let (wait, detail) = error.wait();
            (Some(wait), Some(detail))
        }
        Err(ServiceError::Forge(
            error @ (ForgeError::UnpublishedMerge | ForgeError::UnverifiedSource),
        )) => (
            Some(Wait::ExternalMergeBlocked),
            Some(WaitDetail::Blocked(format!(
                "{error}. Use Recheck after the repair."
            ))),
        ),
        Err(ServiceError::Forge(ForgeError::BaseChanged)) => observation(
            Wait::ForgeBaseChanged,
            "The pull request base changed on GitHub.",
        ),
        Err(ServiceError::Forge(_) | ServiceError::ReviewTransitionDeferred { .. }) => {
            (Some(Wait::ForgeUnknown), None)
        }
        Err(ServiceError::InboxUnavailable { .. }) => (Some(Wait::Question), None),
        Err(ServiceError::DeferredRepositoryBinding) => observation(
            Wait::HostUnknown,
            "Waiting for T3 to discover the registered repository checkout.",
        ),
        Ok(Action::Wait(Wait::DispatchPaused)) => {
            observation(Wait::DispatchPaused, "Waiting for Dispatch to resume.")
        }
        Ok(Action::Wait(Wait::BaseFixPending)) => base_fix_wait(&row.task),
        Err(error) if let Some((reason, detail)) = profiles::refusal(error) => {
            (Some(reason), Some(detail))
        }
        Ok(Action::Wait(reason)) => (Some(*reason), None),
        Ok(action) => runner_wait(action),
        Err(error) => unmapped_wait(error),
    }
}

fn runner_wait(action: &Action) -> (Option<WaitReason>, Option<WaitDetail>) {
    let Action::WaitForGitHubRunners {
        attempts,
        next_retry_ms,
        exhausted,
        failures,
    } = action
    else {
        return (None, None);
    };
    let retry = next_retry_ms.and_then(|ms| {
        time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
            .ok()?
            .format(&time::format_description::well_known::Rfc3339)
            .ok()
    });
    let count = if *attempts == 1 {
        "1 rerun recorded".into()
    } else {
        format!("{attempts} reruns recorded")
    };
    let mut detail = match (exhausted, retry) {
        (true, _) => format!("{count}. The 24-hour retry window ended."),
        (_, Some(at)) => format!("{count}. Next retry no earlier than {at}."),
        _ => format!("{count}. Waiting for GitHub to report a completed attempt."),
    };
    for failure in failures {
        let check = &failure.check;
        let reason = match &failure.link {
            ShortageLink::Needs(cause) => {
                format!("{check:?} failed because it needs {cause:?}, which never got a runner.")
            }
            ShortageLink::Unproven(reason) => format!(
                "{check:?} failed after the shortage and may depend on it, but {reason}. It gets one rerun before the worker is asked."
            ),
            ShortageLink::Unread(reason) => format!(
                "{check:?} failed after the shortage and may depend on it, but {reason}. Nucleus tries again for 5 minutes, then allows one rerun before the worker is asked."
            ),
            ShortageLink::Unconfirmed(cause) => format!(
                "{check:?} failed after {cause:?} was cancelled, and GitHub's reason for that couldn't be read. Nucleus tries again for 5 minutes, then asks the worker."
            ),
        };
        detail.push(' ');
        detail.push_str(&reason);
    }
    (
        Some(WaitReason::GitHubRunners),
        Some(WaitDetail::GitHubRunners(detail)),
    )
}

fn host_wait(row: &TaskRow, error: &HostError) -> (Option<WaitReason>, Option<WaitDetail>) {
    if row.task.phase().is_terminal() && matches!(error, HostError::Binding(_)) {
        return (
            Some(WaitReason::ParentBindingBlocked),
            Some(WaitDetail::Archive(error.to_string())),
        );
    }
    if matches!(error, HostError::RoleReplyPending { .. }) {
        return (
            Some(WaitReason::Starting),
            Some(WaitDetail::Observation(
                "Waiting for T3 to confirm the role assignment.",
            )),
        );
    }
    if let HostError::ProcessCoverage(failure) = error {
        return (
            Some(WaitReason::HostUnknown),
            Some(WaitDetail::ProcessCheck(*failure)),
        );
    }
    let cause = match error {
        HostError::Authentication => Some("T3 rejected the configured credential."),
        HostError::Unavailable => Some("Couldn’t reach T3. Checking again."),
        HostError::Timeout => Some("T3 didn’t respond in time. Checking again."),
        _ => None,
    };
    let detail = if row.task.run().is_none_or(unsent) {
        WaitDetail::BeforeSend(cause)
    } else {
        WaitDetail::Observation(cause.unwrap_or("Waiting for T3."))
    };
    (Some(WaitReason::HostUnknown), Some(detail))
}

pub(super) fn keeps_slot_reservation(
    result: &Result<Action, ServiceError>,
    wait: Option<WaitReason>,
) -> bool {
    wait == Some(WaitReason::Starting)
        || matches!(
            result,
            Ok(Action::Advance(Phase::Working) | Action::Launch { .. })
                | Err(ServiceError::Store(StoreError::StaleTask)
                    | ServiceError::EffectInProgress
                    | ServiceError::ParentRetry { .. })
        )
}

/// An error with no more specific wait still names its cause, except where a
/// later pass reads the newer row or free fence.
fn unmapped_wait(error: &ServiceError) -> (Option<WaitReason>, Option<WaitDetail>) {
    if matches!(
        error,
        ServiceError::Store(StoreError::StaleTask) | ServiceError::EffectInProgress
    ) {
        return (None, None);
    }
    let cause = error_cause(error);
    let cause = format!(
        "{}. Use Recheck after the repair.",
        cause.trim_end_matches('.')
    );
    (
        Some(WaitReason::EngineBlocked),
        Some(WaitDetail::Blocked(cause)),
    )
}

pub(super) fn error_cause(error: &ServiceError) -> String {
    match error {
        ServiceError::Project => "The task's project checkout can't be used. Check its path, base branch and origin against Projects settings".into(),
        error => error.to_string(),
    }
}

/// Failures which the next few seconds are unlikely to clear: a step with no
/// known wait, and a finished task's retained checkout.
pub(super) fn backs_off(
    task: &Task,
    wait: Option<WaitReason>,
    result: &Result<Action, ServiceError>,
) -> bool {
    wait == Some(WaitReason::EngineBlocked)
        || task.phase().is_terminal()
            && matches!(
                result,
                Err(ServiceError::CheckoutRetained(_) | ServiceError::ReportCheckout(_))
            )
}

const VOLUME_WAIT: &str = "The work volume or layout cannot be verified. Checking again.";

pub(super) fn volume_unavailable(result: &Result<Action, ServiceError>) -> bool {
    matches!(result, Err(ServiceError::Workspace(WorkError::Storage(_))))
}

/// The write or removal which keeps this task waiting, and when it began.
pub(super) fn held_call(
    result: &Result<Action, ServiceError>,
) -> Option<(&StorageError, std::time::Instant)> {
    match result {
        Err(ServiceError::Workspace(WorkError::Storage(
            held @ StorageError::CallHeld { since, .. },
        ))) => Some((held, *since)),
        _ => None,
    }
}

fn unsent(run: &nucleus_core::Run) -> bool {
    !run.revoked() && run.last_send_at_ms().is_none() && run.report().is_none()
}

pub(super) fn record_incomplete_observation(
    state: &mut State,
    row: &TaskRow,
    result: &Result<Action, ServiceError>,
) -> Result<(), StoreError> {
    let id = &row.task.identity().id;
    if let Err(ServiceError::Host(error)) = result {
        let checkpoint = match error {
            HostError::ProcessCoverage(nucleus_hosts::ProcessEvidenceFailure::Cwd { pid }) => {
                Some(("cwd_followup", Some(*pid)))
            }
            HostError::HeldThreadMissing { .. } => Some(("retained_thread_read", None)),
            _ => None,
        };
        if let Some((checkpoint, pid)) = checkpoint {
            let mut audit = event("host_observation_incomplete");
            audit.detail = serde_json::json!({"version":row.version, "stage":checkpoint,
                "pid":pid, "reason":error.to_string()})
            .to_string();
            state.store.claim_task_effect(id, &audit, false)?;
        }
    }
    Ok(())
}

pub(super) fn process_check_detail(failure: nucleus_hosts::ProcessEvidenceFailure) -> String {
    use nucleus_hosts::ProcessEvidenceFailure;
    match failure {
        ProcessEvidenceFailure::Timeout => "The local process check timed out. Checking again.",
        ProcessEvidenceFailure::Truncated => {
            "The local process listing was cut short. Checking again."
        }
        ProcessEvidenceFailure::Scope => {
            "Couldn’t verify the checkout and scratch paths. Checking again."
        }
        ProcessEvidenceFailure::Incomplete => "Checking whether the checkout is idle.",
        ProcessEvidenceFailure::Cwd { pid } => {
            return format!(
                "The local process check couldn’t verify the working directory of PID {pid}. Checking again."
            );
        }
    }
    .into()
}

impl State {
    pub(super) fn wait_reason(&self, id: &str) -> Option<WaitReason> {
        self.waits.get(id).and_then(|wait| wait.reason)
    }

    pub(super) fn wait_detail(&self, id: &str) -> Option<&WaitDetail> {
        self.waits.get(id).and_then(|wait| wait.detail.as_ref())
    }

    pub(super) fn set_wait(&mut self, id: &str, reason: Option<WaitReason>) -> bool {
        if !reason.is_some_and(WaitReason::is_profile_wait) {
            self.group_waits.remove(id);
        }
        if reason != Some(WaitReason::Capacity) {
            self.remove_capacity_waiter(id);
        }
        let entry = self.waits.entry(id.into()).or_insert_with(|| TaskWait {
            reason: None,
            since: Instant::now(),
            timed: false,
            detail: None,
        });
        let prior = std::mem::replace(&mut entry.reason, reason);
        if prior == reason {
            return false;
        }
        entry.since = Instant::now();
        entry.detail = None;
        true
    }

    pub(super) fn observe_wait(
        &mut self,
        task: &Task,
        reason: Option<WaitReason>,
    ) -> Result<bool, StoreError> {
        self.observe_wait_detail(task, reason, None)
    }

    pub(super) fn observe_wait_detail(
        &mut self,
        task: &Task,
        reason: Option<WaitReason>,
        detail: Option<WaitDetail>,
    ) -> Result<bool, StoreError> {
        let id = &task.identity().id;
        if reason == Some(WaitReason::Capacity) && self.wait_reason(id) != reason {
            self.enqueue_capacity(task)?;
        }
        // The first pass after restart establishes a baseline for a volatile wait.
        let entered = self.wait_label_changed(task, reason, detail.as_ref());
        if entered {
            self.store
                .record_board_entry(id, i64::try_from(now_ms()).unwrap_or(i64::MAX))?;
        }
        let changed = if matches!(detail, Some(WaitDetail::Archive(_))) {
            self.set_wait(id, reason)
        } else {
            self.apply_observed_wait(task, reason, entered)
        };
        let detail_changed = self.waits.get_mut(id).is_some_and(|wait| {
            if wait.detail == detail {
                return false;
            }
            wait.detail = detail;
            true
        });
        Ok(changed || detail_changed)
    }

    fn wait_label_changed(
        &self,
        task: &Task,
        reason: Option<WaitReason>,
        detail: Option<&WaitDetail>,
    ) -> bool {
        self.waits.get(&task.identity().id).is_some_and(|wait| {
            titles::task_state_label(task, wait.reason, wait.detail.as_ref())
                != titles::task_state_label(task, reason, detail)
        })
    }

    fn apply_observed_wait(
        &mut self,
        task: &Task,
        reason: Option<WaitReason>,
        entered: bool,
    ) -> bool {
        let id = &task.identity().id;
        if task.phase().is_terminal() && task.run().is_none() {
            let changed = self.set_wait(id, None);
            self.waits.remove(id);
            return changed;
        }
        let changed = self.set_wait(id, reason);
        self.waits.get_mut(id).expect("observed wait").timed |= entered;
        changed
    }

    pub(super) fn apply_task_wait(
        &mut self,
        task: &Task,
        reason: Option<WaitReason>,
        entered: bool,
    ) {
        if entered || self.waits.contains_key(&task.identity().id) {
            self.apply_observed_wait(task, reason, entered);
        }
    }
}
