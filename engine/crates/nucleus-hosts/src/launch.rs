use std::path::Path;

use nucleus_core::{LaunchInputs, Run};
use serde::{Deserialize, Serialize};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};

use crate::{
    HostError, ParentRun, T3, parent_thread, parent_thread_for_task, thread_snapshots::ShellCustody,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Binding {
    pub project_id: String,
    pub worktree_path: String,
    pub branch: String,
    /// A terminal task's own child that this binding also accepts. It is an
    /// allowance, so it is never stored or compared as part of the binding.
    #[serde(skip)]
    pub unprepared: Option<Box<UnpreparedChild>>,
}

impl PartialEq for Binding {
    fn eq(&self, other: &Self) -> bool {
        self.project_id == other.project_id
            && self.worktree_path == other.worktree_path
            && self.branch == other.branch
    }
}

impl Eq for Binding {}

/// The launch record of a delegated child that asked T3 for a checkout. T3 never
/// prepares such a child for an outside client, so it holds no worktree or
/// branch and never touched a checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpreparedChild {
    pub thread: String,
    pub project_id: String,
    pub parent: String,
}

impl Binding {
    /// The task's deterministic parent thread ID for this checkout and branch.
    #[must_use]
    pub fn parent_thread(&self) -> String {
        let checkout = Path::new(&self.worktree_path);
        match self.branch.strip_prefix("ns-") {
            Some(task_id) => parent_thread_for_task(checkout, task_id),
            None => parent_thread(checkout),
        }
    }

    /// Whether a thread row or projected thread is the accepted unprepared child.
    pub(crate) fn accepts_unprepared(&self, row: &Value) -> bool {
        self.unprepared.as_ref().is_some_and(|child| {
            row["id"] == child.thread
                && row["projectId"] == child.project_id
                && ShellCustody(row).parent() == Some(child.parent.as_str())
                && ["worktreePath", "branch"]
                    .iter()
                    .all(|key| row.get(key).is_some_and(Value::is_null))
        })
    }

    pub(crate) fn matches_shell_row(&self, row: &Value) -> bool {
        self.accepts_unprepared(row)
            || (row["projectId"] == self.project_id
                && row["worktreePath"] == self.worktree_path
                && row["branch"] == self.branch)
    }

    pub(crate) fn matches_legacy_shard_row(&self, row: &Value, shard: &Self) -> bool {
        row["projectId"] == self.project_id
            && row["worktreePath"] == self.worktree_path
            && (row["branch"] == self.branch
                || row["branch"] == shard.branch
                || row["branch"].is_null())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleProfile {
    pub instance_id: String,
    pub model: String,
    pub runtime_mode: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ModelOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub value: Value,
}

impl RoleProfile {
    pub(crate) fn selection(&self) -> Value {
        let mut selection = json!({"instanceId": self.instance_id, "model": self.model});
        if !self.options.is_empty() {
            selection["options"] = json!(self.options);
        }
        selection
    }
}

#[derive(Clone)]
pub enum Dispatch {
    Create {
        title: String,
        profile: RoleProfile,
    },
    Delegate {
        title: String,
        profile: RoleProfile,
        parent: ParentRun,
    },
    Continue {
        profile: RoleProfile,
    },
}

#[derive(Clone)]
pub struct RunRequest {
    pub binding: Binding,
    pub dispatch: Dispatch,
    pub parent: Option<String>,
    pub text: String,
}

impl RunRequest {
    /// Freeze the native method and exact payload before reserving a run.
    /// Use the instance from `Task::next_launch_instance` on that same task row.
    ///
    /// # Errors
    /// Returns an error if the run request cannot be encoded.
    pub fn inputs(
        &self,
        instance: &str,
        thread: String,
        started_at: u64,
    ) -> Result<LaunchInputs, HostError> {
        self.inputs_for_launch(instance, thread, started_at, false)
    }

    pub(crate) fn inputs_for_launch(
        &self,
        instance: &str,
        thread: String,
        started_at: u64,
        batch_shard: bool,
    ) -> Result<LaunchInputs, HostError> {
        let message = message_id(instance);
        let selection = match &self.dispatch {
            Dispatch::Continue { profile } => Some(profile.selection()),
            _ => None,
        };
        let (method, payload) = match &self.dispatch {
            Dispatch::Create { title, profile } => (
                Method::Create,
                json!({
                    "commandId": instance, "threadId": thread, "projectId": self.binding.project_id, "title": title,
                    "modelSelection": profile.selection(),
                    "runtimeMode": profile.runtime_mode, "interactionMode": "default",
                    "workspaceStrategy": {
                        "type": "existing_worktree", "worktreePath": self.binding.worktree_path, "branch": self.binding.branch,
                    },
                    "initialMessage": {"messageId": message, "text": self.text, "attachments": []},
                }),
            ),
            Dispatch::Delegate {
                title,
                profile,
                parent,
            } => (
                Method::Delegate,
                json!({
                    "type":"delegated_task.request", "commandId":instance,
                    "createdBy":"user", "creationSource":"server",
                    "parentThreadId":parent.thread, "parentRunId":parent.run, "parentNodeId":parent.node,
                    "task":self.text,"title":title,
                    "modelSelection":profile.selection(),
                    "runtimeMode":profile.runtime_mode,"interactionMode":"default",
                    "completionWake":"settled_only",
                }),
            ),
            Dispatch::Continue { profile } => (
                Method::Continue,
                continuation_payload(instance, &thread, &self.text, &profile.selection()),
            ),
        };
        let wire = Wire {
            parent_binding: None,
            batch_shard,
            binding: self.binding.clone(),
            parent: self.parent.clone(),
            method,
            selection,
            payload: to_raw_value(&payload).map_err(|_| HostError::Configuration)?,
        };
        let input = serde_json::to_string(&wire).map_err(|_| HostError::Configuration)?;
        Ok(LaunchInputs {
            thread,
            started_at,
            input,
            scratch: None,
        })
    }
}

impl T3 {
    /// Freeze a report reminder with the exact previous role's wire selection.
    ///
    /// # Errors
    /// Returns an error if the prior reservation's thread or route is invalid.
    pub fn prepare_report_reminder(
        run: &Run,
        binding: &Binding,
        instance: &str,
        started_at: u64,
        text: &str,
    ) -> Result<LaunchInputs, HostError> {
        let prior = Wire::read(run)?;
        if prior.binding != *binding {
            return Err(HostError::binding());
        }
        let thread = run.launch().thread.clone();
        let selection = prior.model_selection()?.ok_or(HostError::binding())?;
        let payload = continuation_payload(instance, &thread, text, &selection);
        let wire = Wire {
            selection: Some(selection),
            binding: prior.binding,
            parent_binding: prior.parent_binding,
            batch_shard: prior.batch_shard,
            parent: prior.parent,
            method: Method::Continue,
            payload: to_raw_value(&payload).map_err(|_| HostError::Configuration)?,
        };
        Ok(LaunchInputs {
            thread,
            started_at,
            input: serde_json::to_string(&wire).map_err(|_| HostError::Configuration)?,
            scratch: None,
        })
    }
}

fn continuation_payload(instance: &str, thread: &str, text: &str, selection: &Value) -> Value {
    json!({
        "type": "message.dispatch", "commandId": instance, "threadId": thread,
        "messageId": message_id(instance), "text": text, "attachments": [],
        "createdBy": "user", "creationSource": "server", "dispatchMode": {"type": "queue_after_active"},
        "modelSelection": selection,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Method {
    Create,
    Delegate,
    Continue,
}

impl Method {
    pub(crate) const fn rpc(self) -> &'static str {
        match self {
            Self::Create => "orchestration.launchThread",
            Self::Delegate | Self::Continue => "orchestration.dispatchCommand",
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a shared reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Wire {
    pub(crate) binding: Binding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_binding: Option<Binding>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) batch_shard: bool,
    pub(crate) method: Method,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) selection: Option<Value>,
    pub(crate) payload: Box<RawValue>,
}

impl Wire {
    pub(crate) fn parent_binding(&self) -> &Binding {
        self.parent_binding.as_ref().unwrap_or(&self.binding)
    }

    pub(crate) const fn is_batch_shard(&self) -> bool {
        self.batch_shard || self.parent_binding.is_some()
    }

    pub(crate) fn assignment_too_large(&self) -> bool {
        let Ok(payload) = serde_json::from_str::<Value>(self.payload.get()) else {
            return false;
        };
        let text = match self.method {
            Method::Delegate => payload["task"].as_str(),
            Method::Create => payload["initialMessage"]["text"].as_str(),
            Method::Continue => payload["text"].as_str(),
        };
        text.is_some_and(|text| crate::assignment_units(text) > crate::T3_ASSIGNMENT_LIMIT)
    }

    pub(crate) fn delegated_parent_run(&self) -> Result<Option<String>, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ParentRunId {
            parent_run_id: String,
        }
        if self.method != Method::Delegate {
            return Ok(None);
        }
        let parent: ParentRunId =
            serde_json::from_str(self.payload.get()).map_err(|_| HostError::Configuration)?;
        Ok(Some(parent.parent_run_id))
    }

    fn model_selection(&self) -> Result<Option<Value>, HostError> {
        if self.method == Method::Continue {
            return Ok(self.selection.clone());
        }
        let payload: Value =
            serde_json::from_str(self.payload.get()).map_err(|_| HostError::Configuration)?;
        Ok(payload.get("modelSelection").cloned())
    }

    pub(crate) fn diagnostic(&self) -> String {
        let selection = self.model_selection().ok().flatten().unwrap_or(Value::Null);
        let operation = match self.method {
            Method::Create => self.method.rpc(),
            Method::Delegate => "orchestration.dispatchCommand delegated_task.request",
            Method::Continue => "orchestration.dispatchCommand message.dispatch",
        };
        format!(
            "{operation} instance={:?} model={:?}",
            selection["instanceId"].as_str(),
            selection["model"].as_str()
        )
    }

    pub(crate) fn message_id(&self, instance: &str) -> String {
        if self.method == Method::Delegate {
            format!("message:delegated-task:{instance}")
        } else {
            message_id(instance)
        }
    }

    pub(crate) fn read(run: &Run) -> Result<Self, HostError> {
        let launch = run.launch();
        let wire: Self =
            serde_json::from_str(&launch.input).map_err(|_| HostError::Configuration)?;
        let payload: Value =
            serde_json::from_str(wire.payload.get()).map_err(|_| HostError::Configuration)?;
        if wire.parent_binding.as_ref().is_some_and(|parent| {
            wire.parent.is_none() || parent.project_id != wire.binding.project_id
        }) || wire
            .parent
            .as_ref()
            .is_some_and(|parent| *parent != wire.parent_binding().parent_thread())
        {
            return Err(HostError::binding());
        }
        let message = wire.message_id(&launch.instance);
        let matches = match wire.method {
            Method::Create => {
                let workspace = &payload["workspaceStrategy"];
                payload["threadId"] == launch.thread
                    && wire.parent.is_none()
                    && payload["projectId"] == wire.binding.project_id
                    && workspace["type"] == "existing_worktree"
                    && workspace["worktreePath"] == wire.binding.worktree_path
                    && workspace["branch"] == wire.binding.branch
                    && payload["initialMessage"]["messageId"] == message
            }
            Method::Delegate => {
                payload["type"] == "delegated_task.request"
                    && wire.parent.as_deref() == payload["parentThreadId"].as_str()
                    && wire.parent.is_some()
                    && match &wire.parent_binding {
                        Some(_) => {
                            payload["workspaceStrategy"]["type"] == "existing_worktree"
                                && payload["workspaceStrategy"]["worktreePath"]
                                    == wire.binding.worktree_path
                                && payload["workspaceStrategy"]["branch"] == wire.binding.branch
                        }
                        None => payload.get("workspaceStrategy").is_none(),
                    }
                    && payload["completionWake"] == "settled_only"
                    && launch.thread == delegated_child(&launch.instance)
            }
            // A continuation always pins the provider and model it was reserved for.
            Method::Continue => {
                let selection = &payload["modelSelection"];
                wire.selection.as_ref() == Some(selection)
                    && ["instanceId", "model"]
                        .iter()
                        .all(|key| selection[key].as_str().is_some_and(|id| !id.is_empty()))
                    && payload["type"] == "message.dispatch"
                    && payload["threadId"] == launch.thread
                    && payload["messageId"] == message
                    && payload["dispatchMode"]["type"] == "queue_after_active"
            }
        };
        let reminder_matches =
            run.report_reminder_for().is_none() || wire.method == Method::Continue;
        if matches && reminder_matches && payload["commandId"] == launch.instance {
            Ok(wire)
        } else {
            Err(HostError::binding())
        }
    }
}

/// The child a revoked run's launch would leave unprepared. Only a terminal
/// task may accept it. A launch that is not a readable T3 request names none.
#[must_use]
pub fn unprepared_child(run: &Run) -> Option<UnpreparedChild> {
    let wire = Wire::read(run).ok()?;
    let payload: Value = serde_json::from_str(wire.payload.get()).ok()?;
    // `Wire::read` has already tied a delegate's thread to its launch instance.
    let asked_for_checkout =
        wire.method == Method::Delegate && payload.get("workspaceStrategy").is_some();
    wire.parent
        .filter(|_| run.revoked() && asked_for_checkout)
        .map(|parent| UnpreparedChild {
            thread: run.launch().thread.clone(),
            project_id: wire.binding.project_id,
            parent,
        })
}

/// Read the native binding frozen in a T3 reservation.
///
/// # Errors
/// Returns an error if the reservation is not a valid T3 request.
pub fn launch_binding(run: &Run) -> Result<Binding, HostError> {
    Ok(Wire::read(run)?.binding)
}

/// Read the provider instance frozen in a T3 reservation.
///
/// # Errors
/// Returns an error if the reservation is not a valid T3 request.
pub fn launch_provider_instance(run: &Run) -> Result<Option<String>, HostError> {
    let wire = Wire::read(run)?;
    let selection = wire.model_selection()?;
    Ok(selection
        .as_ref()
        .and_then(|selection| selection["instanceId"].as_str())
        .filter(|instance| !instance.is_empty())
        .map(str::to_owned))
}

/// Name the frozen native operation and profile without including its payload.
#[must_use]
pub fn launch_diagnostic(run: &Run) -> String {
    Wire::read(run).map_or_else(
        |_| "invalid T3 launch binding".into(),
        |wire| wire.diagnostic(),
    )
}

const DELEGATED_THREAD_PREFIX: &str = "thread:delegated-task:";

/// The instance whose fresh launch owns this deterministic native child.
#[must_use]
pub fn child_origin_instance(thread: &str) -> Option<&str> {
    thread
        .strip_prefix(DELEGATED_THREAD_PREFIX)
        .filter(|instance| !instance.is_empty())
}

/// Whether a worker run continues a retained thread. Such a run reuses the
/// task parent's turn instead of holding it at launch.
#[must_use]
pub fn retained_worker_continuation(run: &Run) -> bool {
    run.launch().role == nucleus_core::Role::Worker
        && Wire::read(run).is_ok_and(|wire| wire.method == Method::Continue)
}

pub(crate) fn delegated_child(instance: &str) -> String {
    format!("{DELEGATED_THREAD_PREFIX}{instance}")
}

pub(crate) fn message_id(instance: &str) -> String {
    format!("{instance}-message")
}

#[cfg(test)]
mod batch_tests {
    use nucleus_core::{
        Entry, Forge, Head, Identity, Observation, Observed, Role, Task, Workspace,
        batch::WaveComplete,
    };

    use super::*;

    #[test]
    fn unprepared_allowance_accepts_only_the_recorded_child_without_a_checkout() {
        let plain = Binding {
            project_id: "route".into(),
            branch: "ns-batch-s0".into(),
            worktree_path: "/fixture/ns-batch/s0".into(),
            unprepared: None,
        };
        let binding = Binding {
            unprepared: Some(Box::new(UnpreparedChild {
                thread: "child".into(),
                project_id: "launch".into(),
                parent: "parent".into(),
            })),
            ..plain.clone()
        };
        assert_eq!(binding, plain, "an allowance is not part of the binding");
        let child = json!({
            "id": "child", "projectId": "launch", "worktreePath": null, "branch": null,
            "lineage": {"parentThreadId": "parent", "rootThreadId": "parent",
                "relationshipToParent": "subagent"}
        });
        assert!(binding.matches_shell_row(&child));
        assert!(!plain.matches_shell_row(&child));
        for (key, value) in [
            ("id", json!("other")),
            ("projectId", json!("route")),
            ("worktreePath", json!("/fixture/ns-batch/s0")),
            ("branch", json!("ns-batch-s0")),
            (
                "lineage",
                json!({"parentThreadId": "other", "rootThreadId": "other",
                "relationshipToParent": "subagent"}),
            ),
        ] {
            let mut other = child.clone();
            other[key] = value;
            assert!(!binding.matches_shell_row(&other), "{key}");
        }
        for key in ["worktreePath", "branch"] {
            let mut other = child.clone();
            other.as_object_mut().unwrap().remove(key);
            assert!(!binding.matches_shell_row(&other), "missing {key}");
        }
    }

    #[test]
    fn shard_turn_delegates_under_its_own_checkout_parent_without_workspace_strategy() {
        let shard = Binding {
            project_id: "fixture".into(),
            branch: "ns-batch-s0".into(),
            worktree_path: "/fixture/ns-batch/s0".into(),
            unprepared: None,
        };
        let parent_id = parent_thread(Path::new(&shard.worktree_path));
        let mut task = Task::new(
            Identity {
                id: "batch-s0".into(),
                reference: "fixture-shard".into(),
                repository: "fixture/repo".into(),
                base: "main".into(),
                entry: Entry::Brief,
                origin_thread: None,
            },
            "Fixture".into(),
            None,
        );
        let head: Head = "a".repeat(40).parse().unwrap();
        let observation = Observation {
            forge: Observed::Known(Forge::Absent),
            workspace: Observed::Known(Workspace::Clean(head.clone())),
            host: Observed::Unknown,
        };
        task.reconcile(&observation);
        let instance = task.next_launch_instance().unwrap();
        let request = RunRequest {
            binding: shard.clone(),
            dispatch: Dispatch::Delegate {
                title: "Shard 0 · Wave 1".into(),
                profile: RoleProfile {
                    instance_id: "fixture-worker".into(),
                    model: "fixture".into(),
                    runtime_mode: "full-access".into(),
                    options: vec![],
                },
                parent: ParentRun {
                    thread: parent_id.clone(),
                    run: "parent-run".into(),
                    node: "parent-node".into(),
                },
            },
            parent: Some(parent_id.clone()),
            text: "Fixture wave".into(),
        };
        let inputs = request
            .inputs_for_launch(&instance, delegated_child(&instance), 1, true)
            .unwrap();
        let token = task
            .reserve_grouped_launch(&observation, inputs, &[4; 32], None, "fixture".into())
            .unwrap();
        task.record_send(&instance, 2).unwrap();
        task.record_wave_report(
            &instance,
            token.as_bytes(),
            WaveComplete {
                wave: 1,
                head,
                done_ids: vec![],
                skipped: vec![],
                failed: vec![],
                context_pressure: false,
                code_changed: None,
                summary: "Fixture".into(),
            },
        )
        .unwrap();
        // A delegate that asked for no checkout names no unprepared child.
        let mut revoked = task.clone();
        revoked.revoke_run();
        assert_eq!(unprepared_child(revoked.run().unwrap()), None);
        let run = task.run().unwrap();
        assert_eq!(run.launch().role, Role::Worker);
        let wire = Wire::read(run).unwrap();
        assert!(wire.is_batch_shard());
        assert_eq!(wire.parent_binding(), &shard);
        assert_eq!(wire.binding, shard);
        let payload: Value = serde_json::from_str(wire.payload.get()).unwrap();
        assert_eq!(payload["parentThreadId"], parent_id);
        assert!(payload.get("workspaceStrategy").is_none());
    }
}
