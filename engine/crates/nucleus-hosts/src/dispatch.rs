//! Authorized native writes: control commands, replays and frozen run sends.

use serde_json::{Value, json};

use super::{Binding, HostError, ThreadFence, Wire, clock_ms};

/// A control command bound to the destination read by native reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlDispatch {
    pub(super) binding: Binding,
    pub(super) payload: Value,
    /// The write goes out only while the thread's shell row is still this one.
    pub(super) fence: Option<ThreadFence>,
}

impl ControlDispatch {
    #[must_use]
    pub const fn binding(&self) -> &Binding {
        &self.binding
    }

    /// The exact wire to journal before attempting a revoked run's request stop.
    #[must_use]
    pub fn request_stop_payload(&self) -> Option<&Value> {
        (self.payload["type"] == "runtime-request.respond").then_some(&self.payload)
    }
}

/// A single exact send, scoped to the run and timestamp that authorized it.
pub struct ReplayAuthorization {
    pub(super) instance: String,
    pub(super) thread: String,
    pub(super) input: String,
    pub(super) wire: Wire,
    pub(super) prior_send: Option<u64>,
    pub(super) revoked: bool,
    pub(super) unarchive_fence: Option<ThreadFence>,
    pub(super) queued_continuation: bool,
}

/// Frozen native write whose send marker must be committed before dispatch.
pub struct RunDispatch {
    pub(super) instance: String,
    pub(super) thread: String,
    pub(super) wire: Wire,
    pub(super) queued_continuation: bool,
}

impl ReplayAuthorization {
    #[must_use]
    pub const fn binding(&self) -> &Binding {
        &self.wire.binding
    }

    #[must_use]
    pub fn unarchive(&self) -> Option<ControlDispatch> {
        self.unarchive_fence.as_ref().map(|fence| ControlDispatch {
            binding: self.wire.binding.clone(),
            fence: Some(fence.clone()),
            payload: json!({
                "type":"thread.unarchive", "commandId":format!("{}-unarchive", self.instance), "threadId":self.thread,
            }),
        })
    }

    /// Apply the marker to the exact task used to prepare the authorization.
    /// Persist the resulting task before using the authorization on the wire.
    ///
    /// # Errors
    /// Returns an error if the run or its delivery state changed after authorization.
    pub fn record(self, task: &mut nucleus_core::Task) -> Result<RunDispatch, HostError> {
        let run = task.run().ok_or(HostError::binding())?;
        if self.unarchive_fence.is_some()
            || run.launch().instance != self.instance
            || run.launch().input != self.input
            || run.revoked() != self.revoked
            || (!run.revoked() && run.report().is_some())
            || run.last_send_at_ms() != self.prior_send
        {
            return Err(HostError::binding());
        }
        task.record_send(&self.instance, clock_ms()?)
            .map_err(|_| HostError::binding())?;
        Ok(RunDispatch {
            instance: self.instance,
            thread: self.thread,
            queued_continuation: self.queued_continuation,
            wire: self.wire,
        })
    }
}
