//! Classifying T3's durable command and launch rejections.

use super::{Method, RoleProfile, Value, Wire};

pub(super) fn available(provider: &Value, profile: &RoleProfile) -> bool {
    provider["instanceId"] == profile.instance_id
        && provider["enabled"] == true
        && provider["status"] == "ready"
        && matches!(
            profile.runtime_mode.as_str(),
            "approval-required" | "auto-accept-edits" | "auto" | "full-access"
        )
        && match provider.get("supportedRuntimeModes") {
            None => true,
            Some(modes) => modes.as_array().is_some_and(|modes| {
                modes.is_empty() || modes.iter().any(|mode| mode == &profile.runtime_mode)
            }),
        }
        && provider["models"]
            .as_array()
            .is_some_and(|models| models.iter().any(|model| model["slug"] == profile.model))
}

pub(super) fn rejected(cause: &Value, wire: &Wire, instance: &str) -> bool {
    if wire.method == Method::Continue || wire.method == Method::Delegate {
        let command = if wire.method == Method::Delegate {
            "delegated_task.request"
        } else {
            "message.dispatch"
        };
        return command_rejected(cause, instance, command);
    }
    launch_rejection(cause, instance, &wire.binding.project_id).is_some()
}

pub(super) enum LaunchRejection {
    Create,
    InitialMessage,
}

pub(super) fn launch_rejection(
    cause: &Value,
    instance: &str,
    project: &str,
) -> Option<LaunchRejection> {
    let error = command_failure(cause, instance)?;
    let defect = &error["cause"];
    if error["_tag"] != "OrchestrationV2ThreadLaunchError"
        || error["projectId"] != project
        || !defect_named(defect, "ThreadLaunchError")
    {
        return None;
    }
    [
        (
            "create-thread",
            instance.to_owned(),
            "thread.create",
            LaunchRejection::Create,
        ),
        (
            "dispatch-message",
            format!("{instance}:initial-message"),
            "message.dispatch",
            LaunchRejection::InitialMessage,
        ),
    ]
    .into_iter()
    .find_map(|(operation, command_id, command, rejected)| {
        ((defect["operation"] == operation
            || defect["message"] == format!("Thread launch {instance} failed during {operation}."))
            && rejected_command(&defect["cause"], &command_id, command))
        .then_some(rejected)
    })
}

pub(super) fn dispatch_rejected(cause: &Value, id: &str) -> bool {
    command_rejected(cause, id, "message.dispatch")
}

pub(super) fn command_rejected(cause: &Value, id: &str, command: &str) -> bool {
    command_failure(cause, id).is_some_and(|error| {
        error["_tag"] == "OrchestrationV2DispatchCommandError"
            && error["commandType"] == command
            && rejected_command(&error["cause"], id, command)
    })
}

pub(super) fn command_failure<'a>(cause: &'a Value, id: &str) -> Option<&'a Value> {
    let [reason] = cause.as_array()?.as_slice() else {
        return None;
    };
    let error = &reason["error"];
    (reason["_tag"] == "Fail" && error["commandId"] == id).then_some(error)
}

pub(super) fn defect_named(value: &Value, name: &str) -> bool {
    value["name"] == name || value["_tag"] == name
}

pub(super) fn rejected_command(value: &Value, id: &str, command: &str) -> bool {
    defect_named(value, "OrchestratorCommandPreviouslyRejectedError")
        && value["commandId"]
            .as_str()
            .is_none_or(|actual| actual == id)
        && value["commandType"]
            .as_str()
            .is_none_or(|actual| actual == command)
        && (value["commandId"] == id
            || value["message"].as_str().is_some_and(|message| {
                message.starts_with(&format!("Command {id} was previously rejected: "))
            }))
}

#[cfg(test)]
mod tests {
    use serde_json::{json, value::to_raw_value};

    use super::*;
    use crate::Binding;

    #[test]
    fn effect_defects_identify_only_the_rejected_reserved_command() {
        let instance = "task-fixture-run-2";
        let binding = Binding {
            project_id: "fixture-project".into(),
            worktree_path: "/fixture".into(),
            branch: "fixture-branch".into(),
            unprepared: None,
        };
        let wire = |method| Wire {
            binding: binding.clone(),
            parent_binding: None,
            batch_shard: false,
            parent: None,
            method,
            selection: None,
            payload: to_raw_value(&json!({})).expect("fixture wire"),
        };
        let defect = |command: &str, command_type: &str| {
            json!({
                "name": "OrchestratorCommandPreviouslyRejectedError",
                "message": format!("Command {command} was previously rejected: Failed to dispatch orchestration command {command_type} ({command})."),
            })
        };
        let continuation = json!([{"_tag":"Fail","error":{
            "_tag":"OrchestrationV2DispatchCommandError",
            "commandId":instance,
            "commandType":"message.dispatch",
            "message": defect(instance, "message.dispatch")["message"],
            "cause":defect(instance, "message.dispatch"),
        }}]);
        assert!(rejected(&continuation, &wire(Method::Continue), instance));
        assert!(!rejected(
            &continuation,
            &wire(Method::Continue),
            "different-command"
        ));
        for (stage, command, kind) in [
            ("create-thread", instance.to_owned(), "thread.create"),
            (
                "dispatch-message",
                format!("{instance}:initial-message"),
                "message.dispatch",
            ),
        ] {
            let mut launch = json!([{"_tag":"Fail","error":{
                "_tag":"OrchestrationV2ThreadLaunchError",
                "commandId":instance,
                "projectId":binding.project_id,
                "message":"Failed to launch thread",
                "cause":{
                    "name":"ThreadLaunchError",
                    "message":format!("Thread launch {instance} failed during {stage}."),
                    "cause":defect(&command, kind),
                },
            }}]);
            assert!(rejected(&launch, &wire(Method::Create), instance));
            launch[0]["error"]["cause"]["cause"] = defect("different-command", kind);
            assert!(!rejected(&launch, &wire(Method::Create), instance));
        }
    }
}
