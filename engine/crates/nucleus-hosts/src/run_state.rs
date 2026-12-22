//! Run-state helpers shared by observation, replay and stop.

use super::{
    ControlDispatch, Duration, Host, HostError, LATE_REPLY_MS, Method, MissingReceipt,
    PREPARING_STALL_MS, Projection, Role, Run, RunObservation, RunState, ShellCustody, StopMode,
    StopProgress, SystemTime, ThreadFence, UNIX_EPOCH, Value, Wire, json,
};

pub(super) fn stop_command(
    run: &Run,
    wire: &Wire,
    thread: &Projection,
    fence: &ThreadFence,
    mode: StopMode,
    now_ms: u64,
) -> Option<StopProgress> {
    let launch = run.launch();
    let message = wire.message_id(&launch.instance);
    if let Some((command, target)) = thread.stop_command(&message) {
        let dispatch = ControlDispatch {
            binding: wire.binding.clone(),
            fence: None,
            payload: json!({
                "type": command, "commandId": format!("{}-{command}", launch.instance),
                "threadId": launch.thread, "runId": target,
            }),
        };
        return Some(
            if mode != StopMode::Cancel && is_preparing_stalled(run, Some(thread), &message, now_ms)
            {
                StopProgress::PreparingStalled(dispatch)
            } else {
                StopProgress::Write(dispatch)
            },
        );
    }
    let (request, decision) = match thread.pending_request_stop(&message) {
        Ok(stop) => stop?,
        Err(reason) => {
            host_log!("{}: request stop withheld: {reason}", launch.instance);
            return None;
        }
    };
    if fence.has_newer_thread_delta(thread.sequence()) {
        host_log!(
            "{}: request stop withheld: a newer T3 shell update makes the thread snapshot stale",
            launch.instance
        );
        return None;
    }
    Some(StopProgress::Write(ControlDispatch {
        binding: wire.binding.clone(),
        fence: Some(fence.clone()),
        payload: json!({
            "type": "runtime-request.respond",
            "commandId": format!("{}-stop-request-{request}", launch.instance),
            "threadId": launch.thread, "requestId": request, "decision": decision,
        }),
    }))
}

pub(super) fn archive_command(run: &Run, wire: &Wire, fence: ThreadFence) -> StopProgress {
    let launch = run.launch();
    StopProgress::Write(ControlDispatch {
        binding: wire.binding.clone(),
        fence: Some(fence),
        payload: json!({
            "type":"thread.archive", "commandId":format!("{}-archive", launch.instance), "threadId":launch.thread,
        }),
    })
}

pub(super) fn clock_ms() -> Result<u64, HostError> {
    let clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| HostError::Uncertain)?;
    u64::try_from(clock.as_millis()).map_err(|_| HostError::Uncertain)
}

pub(super) fn current(run: &Run, state: RunState) -> Host {
    Host::Current {
        instance: run.launch().instance.clone(),
        state,
    }
}

pub(super) fn assignment_rejected(run: &Run) -> RunObservation {
    RunObservation {
        host: current(run, RunState::AssignmentRejected),
        activity: None,
        progress_at_ms: None,
        provider_limit: None,
        routing: None,
    }
}

pub(super) fn retained_row_matches(wire: &Wire, row: &Value) -> bool {
    wire.binding.matches_shell_row(row)
        && wire
            .parent
            .as_deref()
            .is_none_or(|parent| ShellCustody(row).parent() == Some(parent))
}

pub(super) fn worker_continuation(run: &Run, wire: &Wire) -> bool {
    run.launch().role == Role::Worker && wire.method == Method::Continue
}

pub(super) fn queued_continuation(run: &Run, wire: &Wire) -> bool {
    !run.revoked() && wire.method == Method::Continue
}

pub(super) fn missing_receipt(run: &Run, wire: &Wire) -> MissingReceipt {
    if queued_continuation(run, wire) || worker_continuation(run, wire) {
        // A revoked worker is observed on the same terms. It is never authorized to send.
        MissingReceipt::Queue
    } else if wire.method == Method::Continue {
        MissingReceipt::RevokedContinuation
    } else {
        MissingReceipt::Fresh
    }
}

pub(super) fn is_preparing_stalled(
    run: &Run,
    thread: Option<&Projection>,
    message_id: &str,
    now_ms: u64,
) -> bool {
    thread.is_some_and(|thread| thread.is_preparing(message_id))
        && run
            .last_send_at_ms()
            .is_some_and(|sent| now_ms.saturating_sub(sent) >= PREPARING_STALL_MS)
}

pub(super) fn role_reply_wait(run: &Run, now_ms: u64) -> Option<Duration> {
    let sent = run.last_send_at_ms()?;
    let remaining = LATE_REPLY_MS.saturating_sub(now_ms.saturating_sub(sent));
    (remaining > 0).then(|| Duration::from_millis(remaining))
}
