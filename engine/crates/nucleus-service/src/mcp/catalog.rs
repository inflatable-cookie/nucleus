//! Self-contained MCP tool catalog with JSON Schemas and external-model descriptions.

use serde_json::{Value, json};

const BRIEF_GUIDANCE: &str = "\
Markdown brief starting with YAML frontmatter (`--- ... ---`). \
Frontmatter requires `queue.complexity` (`very_low`, `low`, `medium`, `high`, or `very_high`) and supports optional \
`queue.weight` (`light`, `normal`, `heavy`), `queue.lanes` (array of lane keys), `queue.dependsOn` (array of task refs like `project#123` or task IDs), \
`queue.mergeHold` (boolean, paired with `queue.mergeHoldReason` of 1-4000 chars for a planner-owned merge hold), `queue.priority` (`normal` or `promoted`), \
`queue.reportOnly` (boolean), and `queue.reportLane` (delivery lane key for report-only tasks).";

const KNOWN_TOOLS: &[&str] = &[
    // Discovery & reads
    "projects_list",
    "plan_get",
    "items_list",
    "decisions_list",
    "tasks_list",
    "task_get",
    "task_next",
    "task_history",
    "attention_list",
    "lane_runway_get",
    "lane_runway_set",
    "lane_phase_done",
    "lane_pause",
    "lane_sequence_get",
    "lane_sequence_set",
    "lane_sequence_step_append",
    "lane_sequence_step_insert",
    "lane_sequence_step_remove",
    "lane_sequence_assess",
    "lane_sequence_promote_stage",
    "lane_checkpoint_prepare",
    "lane_wakeup_acknowledge",
    "milestone_list",
    "milestone_get",
    "milestone_add",
    "milestone_edit",
    "milestone_lane_add",
    "milestone_lane_remove",
    "milestone_reopen",
    "milestone_activate",
    "milestone_close",
    "milestone_cancel",
    "milestone_wakeup_acknowledge",
    // Planning & item writes
    "plan_set",
    "lane_put",
    "lane_status",
    "item_add",
    "item_edit",
    "item_park",
    "item_drop",
    "item_reopen",
    "item_promote",
    "decision_add",
    // Task control
    "task_add",
    "task_move",
    "task_answer",
    "task_amend",
    "task_hold",
    "task_release",
    "task_cancel",
    "task_promote",
    "task_demote",
    "task_recheck",
    "task_done",
    "task_complete",
    "task_set_dependencies",
    "task_set_prerequisite_wait",
];

#[must_use]
pub(super) fn is_known_tool(name: &str) -> bool {
    KNOWN_TOOLS.contains(&name)
}

fn tool(name: &str, description: &str, input_schema: Value, read_only: bool) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("name".into(), Value::String(name.into()));
    object.insert("description".into(), Value::String(description.into()));
    object.insert("inputSchema".into(), input_schema);
    object.insert("annotations".into(), json!({ "readOnlyHint": read_only }));
    Value::Object(object)
}

fn project_prop() -> Value {
    json!({
        "type": "string",
        "description": "Active project key or exact project name (discover via `projects_list`)."
    })
}

fn task_prop() -> Value {
    json!({
        "type": "string",
        "description": "Task identifier: either the task ID (e.g. `t-...`) or project task reference (e.g. `nucleus#1836`)."
    })
}

fn sequence_fence() -> Value {
    json!({
        "type": "object",
        "properties": {
            "revision": { "type": "integer", "minimum": 1 },
            "stepId": { "type": "string" },
            "authorizationId": { "type": "string" }
        },
        "required": ["revision", "stepId", "authorizationId"],
        "additionalProperties": false
    })
}

fn peer_targets_schema() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "type": {"enum": ["task_ref", "task", "lead"]},
                "reference": {"type": "string", "description": "A task reference such as project#42 for task_ref"},
                "projectId": {"type": "string", "description": "The project registry ID for a lead or a saved task target"},
                "leadId": {"type": "string"},
                "taskId": {"type": "string"},
                "progress": {"type": "object", "description": "Current state from a sequence read"}
            },
            "required": ["type"]
        }
    })
}

fn runway_items_schema() -> Value {
    json!({
        "type": "array",
        "description": "Upcoming items in order. Omit done items. Keep an existing item's ID to edit it, or omit the ID to add a new item.",
        "items": {
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "title": {"type": "string"},
                "type": {"enum": ["phase", "gate"]},
                "intent": {"type": "string"},
                "kind": {"enum": ["ui_check", "decision", "wait"]},
                "targets": peer_targets_schema()
            },
            "required": ["title", "type"],
            "oneOf": [
                {"properties": {"type": {"const": "phase"}}, "required": ["intent"]},
                {"properties": {"type": {"const": "gate"}, "kind": {"enum": ["ui_check", "decision"]}}, "required": ["kind"]},
                {"properties": {"type": {"const": "gate"}, "kind": {"const": "wait"}}, "required": ["kind", "targets"]}
            ],
            "additionalProperties": false
        }
    })
}

fn runway_tools() -> impl Iterator<Item = Value> {
    [
        ("lane_runway_get", "Read a lane's runway, current state and history.", true),
        ("lane_runway_set", "Replace the upcoming runway and record the change in history.", false),
        ("lane_phase_done", "Mark the current phase done and advance to the next runway item.", false),
        ("lane_pause", "Pause the runway at its current position.", false),
    ].into_iter().map(|(name, description, read_only)| {
        let mut properties = json!({"project": project_prop(), "lane": {"type": "string"}});
        let mut required = vec!["project", "lane"];
        if name == "lane_runway_set" {
            properties["runway"] = runway_items_schema();
            required.push("runway");
        }
        tool(name, description, json!({
            "type": "object", "properties": properties, "required": required, "additionalProperties": false
        }), read_only)
    })
}

fn sequence_step_tool(name: &str, description: &str, insert: bool, remove: bool) -> Value {
    let mut properties = json!({
        "project": project_prop(), "lane": {"type": "string"},
        "revision": {"type": "integer", "minimum": 0}, "reason": {"type": "string"}
    });
    let mut required = vec!["project", "lane", "revision", "reason"];
    if remove {
        properties["stepId"] = json!({"type": "string"});
        required.push("stepId");
    } else {
        properties["step"] = json!({"type": "object", "properties": {
            "id": {"type": "string"}, "type": {"enum": ["stage", "checkpoint"]},
            "title": {"type": "string"}, "instructions": {"type": "string"},
            "kind": {"enum": ["operator_review", "ui_check", "decision", "replan", "peer_work", null]},
            "targets": peer_targets_schema(),
            "status": {"enum": ["pending"]}, "leads": {"type": "array", "items": {
                "type": "object", "properties": {"leadId": {"type": "string"}},
                "required": ["leadId"], "additionalProperties": false
            }}
        }, "required": ["type", "title"], "additionalProperties": false});
        required.push("step");
        if insert {
            properties["beforeStepId"] = json!({"type": "string"});
            required.push("beforeStepId");
        }
    }
    tool(
        name,
        description,
        json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false}),
        false,
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "declarative JSON Schema catalog for lane sequences"
)]
fn sequence_tools() -> Vec<Value> {
    vec![
        tool(
            "lane_sequence_get",
            "Read the lane sequence, current barrier, peer targets, lead assessments and recorded authorization.",
            json!({
                "type": "object",
                "properties": { "project": project_prop(), "lane": { "type": "string" } },
                "required": ["project", "lane"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "lane_sequence_set",
            "Replace upcoming sequence steps at the expected revision. Preserve protected steps from the read. Saving revokes the active authorization and never grants a new one.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "lane": { "type": "string" },
                    "revision": { "type": "integer", "minimum": 0 },
                    "reason": { "type": "string" },
                    "steps": { "type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "type": { "enum": ["stage", "checkpoint"] },
                            "title": { "type": "string" },
                            "instructions": { "type": "string" },
                            "kind": { "enum": ["operator_review", "ui_check", "decision", "replan", "peer_work", null] },
                            "status": { "enum": ["pending", "active", "halted", "done", "reached"] },
                            "targets": peer_targets_schema(),
                            "leads": { "type": "array", "items": {
                                "type": "object", "properties": {
                                    "leadId": { "type": "string" },
                                    "taskId": { "type": ["string", "null"] }
                                },
                                "required": ["leadId"], "additionalProperties": false
                            }}
                        },
                        "required": ["type", "title"], "additionalProperties": false
                    }}
                },
                "required": ["project", "lane", "revision", "reason", "steps"],
                "additionalProperties": false
            }),
            false,
        ),
        sequence_step_tool(
            "lane_sequence_step_append",
            "Append a pending step",
            false,
            false,
        ),
        sequence_step_tool(
            "lane_sequence_step_insert",
            "Insert a pending step before another",
            true,
            false,
        ),
        sequence_step_tool(
            "lane_sequence_step_remove",
            "Remove a pending step",
            false,
            true,
        ),
        tool(
            "lane_sequence_assess",
            "Record a lead assessment at the published integration head under an active authorization. For mundane drift supply the full repaired brief, including any extra dependencies. Flag material or uncertain drift for the operator.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "lane": { "type": "string" },
                    "lead": { "type": "string" },
                    "assessment": {
                        "type": "object",
                        "properties": {
                            "fence": sequence_fence(),
                            "itemVersion": { "type": "integer", "minimum": 1 },
                            "repository": { "type": "string" },
                            "head": { "type": "string", "description": "Full published integration SHA." },
                            "outcome": { "enum": ["ready", "repaired", "material_drift", "unpromotable"] },
                            "reason": { "type": "string" },
                            "repairedBrief": { "type": "string" }
                        },
                        "required": ["fence", "itemVersion", "head", "outcome", "reason"],
                        "additionalProperties": false
                    }
                },
                "required": ["project", "lane", "lead", "assessment"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "lane_sequence_promote_stage",
            "Assess a whole authorized stage at one published integration head and promote its eligible leads. A material drift or unpromotable assessment halts admission. Linked leads return their existing task references.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "lane": { "type": "string" },
                    "stage": {
                        "type": "object",
                        "properties": {
                            "fence": sequence_fence(),
                            "repository": { "type": "string" },
                            "head": { "type": "string", "description": "Full published integration SHA." },
                            "assessments": { "type": "array", "items": {
                                "type": "object",
                                "properties": {
                                    "leadId": { "type": "string" },
                                    "itemVersion": { "type": "integer", "minimum": 1, "description": "Required for unlinked leads. Read it from leadVersions." },
                                    "outcome": { "enum": ["ready", "repaired", "material_drift", "unpromotable"] },
                                    "reason": { "type": "string" },
                                    "repairedBrief": { "type": "string" }
                                },
                                "required": ["leadId", "outcome", "reason"],
                                "additionalProperties": false
                            }}
                        },
                        "required": ["fence", "head", "assessments"],
                        "additionalProperties": false
                    }
                },
                "required": ["project", "lane", "stage"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "lane_checkpoint_prepare",
            "Retired: always refuses. Discuss a reached checkpoint or material drift with the operator in the planner thread, then authorize with the relayed go-ahead or revise the plan first.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "lane": { "type": "string" },
                    "handoff": {
                        "type": "object",
                        "properties": {
                            "revision": { "type": "integer", "minimum": 1 },
                            "wakeupId": { "type": "string" },
                            "previousSummary": { "type": ["string", "null"] },
                            "summary": { "type": "string" },
                            "recommendation": { "enum": ["continue", "redirect", "pause"] }
                        },
                        "required": ["revision", "wakeupId", "summary"],
                        "additionalProperties": false
                    }
                },
                "required": ["project", "lane", "handoff"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "lane_wakeup_acknowledge",
            "Acknowledge a lane wakeup from attention_list after handling it. This records handling only.",
            json!({
                "type": "object",
                "properties": { "project": project_prop(), "id": { "type": "string" } },
                "required": ["project", "id"],
                "additionalProperties": false
            }),
            false,
        ),
    ]
}

fn request_id_prop() -> Value {
    json!({
        "type": "string",
        "description": "Optional request ID for durable replay of a lost response."
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "declarative JSON Schema catalog for milestones"
)]
fn milestone_tools() -> Vec<Value> {
    vec![
        tool(
            "milestone_list",
            "List scope-bound milestones for a project, including revision, status, outcome, and lane memberships.",
            json!({
                "type": "object",
                "properties": { "project": project_prop() },
                "required": ["project"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "milestone_get",
            "Read one milestone by ID, including its revision, status, outcome, and lane memberships.",
            json!({
                "type": "object",
                "properties": { "project": project_prop(), "id": { "type": "string" } },
                "required": ["project", "id"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "milestone_add",
            "Create a new draft milestone for a project. `milestone_qa` and `release` require `reportLaneKey`; `checkpoint` forbids it.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string", "description": "Optional milestone ID (auto-generated when omitted)." },
                    "title": { "type": "string", "description": "Nonempty milestone title." },
                    "scope": { "type": "string", "description": "Optional milestone scope summary." },
                    "targetKind": { "type": "string", "enum": ["milestone_qa", "release", "checkpoint"] },
                    "reportLaneKey": { "type": ["string", "null"], "description": "Required delivery lane key for milestone_qa and release." },
                    "lanes": { "type": "array", "items": { "type": "string" }, "description": "Optional initial lane keys to attach in draft." },
                    "requestId": { "type": "string", "description": "Required caller-known request ID for durable replay of a lost response." }
                },
                "required": ["project", "title", "targetKind", "requestId"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "milestone_edit",
            "Replace a draft milestone's editable fields at the expected revision.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string" },
                    "revision": { "type": "integer", "minimum": 1 },
                    "title": { "type": "string" },
                    "scope": { "type": "string" },
                    "targetKind": { "type": "string", "enum": ["milestone_qa", "release", "checkpoint"] },
                    "reportLaneKey": { "type": ["string", "null"] },
                    "reason": { "type": "string" },
                    "requestId": request_id_prop()
                },
                "required": ["project", "id", "revision", "title", "targetKind"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "milestone_lane_add",
            "Attach an open or done lane to a draft milestone at the expected revision.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string" },
                    "revision": { "type": "integer", "minimum": 1 },
                    "lane": { "type": "string" },
                    "requestId": request_id_prop()
                },
                "required": ["project", "id", "revision", "lane"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "milestone_lane_remove",
            "Remove an active lane from a draft milestone at the expected revision with a nonblank reason.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string" },
                    "revision": { "type": "integer", "minimum": 1 },
                    "lane": { "type": "string" },
                    "reason": { "type": "string" },
                    "requestId": request_id_prop()
                },
                "required": ["project", "id", "revision", "lane", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "milestone_reopen",
            "Reopen an open or qa_failed milestone back to draft at the expected revision with a nonblank reason, preserving memberships.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string" },
                    "revision": { "type": "integer", "minimum": 1 },
                    "reason": { "type": "string" },
                    "requestId": request_id_prop()
                },
                "required": ["project", "id", "revision", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "milestone_activate",
            "Activate a draft milestone at the expected revision. Requires at least one active member.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string" },
                    "revision": { "type": "integer", "minimum": 1 },
                    "requestId": request_id_prop()
                },
                "required": ["project", "id", "revision"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "milestone_close",
            "Close or redirect a milestone waiting in check_in after explicit operator confirmation in the planner-thread conversation. Explicit `outcome` is required for `release` (`release_approved`/`approve`, `held`/`hold`, `redirected`/`redirect`); on `checkpoint`, `outcome` defaults to `checked` when omitted (`checked`/`continue`, `held`/`hold`, `redirected`/`redirect`).",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string" },
                    "revision": { "type": "integer", "minimum": 1 },
                    "outcome": {
                        "type": "string",
                        "enum": ["release_approved", "checked", "held", "redirected", "approve", "approve_release", "continue", "hold", "redirect"],
                        "description": "Required for `release` (`release_approved`, `held`, `redirected`); optional for `checkpoint` (defaults to `checked`)."
                    },
                    "reason": { "type": "string" },
                    "relayed": { "type": "string", "description": "Optional exact quote of the operator's approval or direction." },
                    "requestId": request_id_prop()
                },
                "required": ["project", "id", "revision", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "milestone_cancel",
            "Cancel a draft, open, or qa_failed milestone at the expected revision with a nonblank reason, ending active memberships.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string" },
                    "revision": { "type": "integer", "minimum": 1 },
                    "reason": { "type": "string" },
                    "requestId": request_id_prop()
                },
                "required": ["project", "id", "revision", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "milestone_wakeup_acknowledge",
            "Acknowledge a milestone wakeup from attention_list after handling it. This records handling only.",
            json!({
                "type": "object",
                "properties": { "project": project_prop(), "id": { "type": "string" } },
                "required": ["project", "id"],
                "additionalProperties": false
            }),
            false,
        ),
    ]
}

/// Return the full MCP tool catalog exposed over both HTTP and stdio transports.
#[must_use]
pub(super) fn definitions() -> Vec<Value> {
    let mut tools = discovery_tools();
    tools.extend(planning_write_tools());
    tools.extend(sequence_tools());
    tools.extend(runway_tools());
    tools.extend(milestone_tools());
    tools.extend(task_control_tools());
    tools
}

#[expect(
    clippy::too_many_lines,
    reason = "declarative JSON Schema catalog for discovery tools"
)]
fn discovery_tools() -> Vec<Value> {
    vec![
        tool(
            "projects_list",
            "List active Nucleus projects, their keys, names, and registered repositories (origin and base branch). Call this first to discover valid project keys and repositories without local filesystem access.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "plan_get",
            "Read a project's ordered plan (version and lane steps with horizon, doneWhen, statusNote), all lane documents, active/finished lane summaries, and idle status.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop()
                },
                "required": ["project"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "items_list",
            "List planning items (leads and papercuts) for a project, including their IDs, versions, states, attached lanes, bodies, and timestamps.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "kind": {
                        "type": "string",
                        "enum": ["lead", "papercut"],
                        "description": "Optional filter by item kind."
                    },
                    "state": {
                        "type": "string",
                        "enum": ["open", "parked", "promoted", "dropped"],
                        "description": "Optional filter by item state."
                    }
                },
                "required": ["project"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "decisions_list",
            "List operator decisions recorded for a project, including options and any recorded operator answer.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "pending": {
                        "type": "boolean",
                        "description": "When true, return only unanswered, non-withdrawn decisions."
                    }
                },
                "required": ["project"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "tasks_list",
            "List tasks across active projects (or filtered to one project, phase, lane, or attention bucket) with their IDs, references, versions, phases, waits, holds, PRs, and dependency status.",
            json!({
                "type": "object",
                "properties": {
                    "project": {
                        "type": "string",
                        "description": "Optional active project key or name to filter by."
                    },
                    "phase": {
                        "type": "string",
                        "enum": ["queued", "working", "reviewing", "merging", "closing", "report_ready", "blocked", "error", "done", "cancelled"],
                        "description": "Optional task phase filter."
                    },
                    "lane": {
                        "type": "string",
                        "description": "Optional lane key filter."
                    },
                    "attention": {
                        "type": "string",
                        "enum": ["attention", "active", "waiting", "finished"],
                        "description": "Optional attention bucket filter."
                    }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "task_get",
            "Read the full detail for one task, including its held brief, version, phase, wait reason, question, hold, PR, verdict, report artifact, allowance, and active run view.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop()
                },
                "required": ["task"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "task_next",
            "Inspect a task's current version, wait reason, open question, answer form, holds, dependencies, and the exact list of currently available commands with their readiness (`ready`, `pending`, or `unavailable`).",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop()
                },
                "required": ["task"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "task_history",
            "Read the audit and lifecycle event history for a task in reverse chronological order.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "before": {
                        "type": "integer",
                        "description": "Optional sequence number cursor for pagination."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "description": "Maximum number of events to return (default 30)."
                    }
                },
                "required": ["task"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "attention_list",
            "Surface tasks requiring attention, tasks with open questions or holds/waits, pending decisions, unresolved lane sequence wakeups, and unresolved milestone wakeups across active projects (or one project).",
            json!({
                "type": "object",
                "properties": {
                    "project": {
                        "type": "string",
                        "description": "Optional active project key or name to scope the summary."
                    }
                },
                "additionalProperties": false
            }),
            true,
        ),
    ]
}

#[expect(
    clippy::too_many_lines,
    reason = "declarative JSON Schema catalog for planning write tools"
)]
fn planning_write_tools() -> Vec<Value> {
    vec![
        tool(
            "plan_set",
            "Replace a project's ordered plan lanes. Version-fenced: pass the current `version` returned by `plan_get` (0 for a new plan); a concurrent edit fails with a conflict.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Current plan version from `plan_get` (optimistic concurrency fence)."
                    },
                    "lanes": {
                        "type": "array",
                        "description": "Ordered list of lanes in the plan.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "key": { "type": "string", "description": "Lane key (lowercase letters, digits, hyphens)." },
                                "horizon": { "type": "string", "enum": ["now", "next", "later"] },
                                "doneWhen": { "type": "string", "description": "Concrete completion criterion for the lane." },
                                "statusNote": { "type": "string", "description": "Short current status note for the lane." }
                            },
                            "required": ["key", "horizon", "doneWhen", "statusNote"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["project", "version", "lanes"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "lane_put",
            "Create or update a planning lane document. Version-fenced: pass `version: 0` to create a new lane, or the current lane `version` from `plan_get` to update it.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "key": { "type": "string", "description": "Lane key (lowercase letters, digits, hyphens)." },
                    "version": { "type": "integer", "minimum": 0, "description": "Expected current lane version (0 when creating)." },
                    "title": { "type": "string", "description": "Human-readable lane title." },
                    "aim": { "type": "string", "description": "Short statement of the lane's goal." },
                    "document": { "type": "string", "description": "Full Markdown document for the lane." },
                    "runway": runway_items_schema()
                },
                "required": ["project", "key", "version", "title", "aim", "document"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "lane_status",
            "Set a lane's disposition (`open`, `done`, or `dropped`). `done` and `dropped` require a non-empty `note`.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "key": { "type": "string", "description": "Lane key." },
                    "status": { "type": "string", "enum": ["open", "done", "dropped"] },
                    "note": { "type": "string", "description": "Required closing note when status is `done` or `dropped`." }
                },
                "required": ["project", "key", "status"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "item_add",
            "Create a new lead or papercut in a project. For leads intended to be promoted to tasks, the body can carry brief YAML frontmatter with `queue.complexity`.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "kind": { "type": "string", "enum": ["lead", "papercut"] },
                    "title": { "type": "string", "description": "Concise item title." },
                    "body": { "type": "string", "description": "Markdown description or brief draft." },
                    "lanes": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional lane keys to attach this item to."
                    }
                },
                "required": ["project", "kind", "title", "body"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "item_edit",
            "Edit an existing lead or papercut's title, body, and attached lanes. Pass `version` from `items_list` for optimistic concurrency checking.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string", "description": "Item ID (e.g. `i-...`)." },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "lanes": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "version": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional expected item version from `items_list`."
                    }
                },
                "required": ["project", "id", "title", "body"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "item_park",
            "Park an open planning item with a reason and optional revisit date/note.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string", "description": "Item ID." },
                    "reason": { "type": "string", "description": "Why this item is parked." },
                    "revisitAt": { "type": "string", "description": "Optional revisit date or trigger." }
                },
                "required": ["project", "id", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "item_drop",
            "Drop a planning item as `completed` or `deprecated` with an optional reason and version fence.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string", "description": "Item ID." },
                    "disposition": {
                        "type": "string",
                        "enum": ["completed", "deprecated"],
                        "description": "Defaults to `deprecated`."
                    },
                    "reason": { "type": "string" },
                    "version": { "type": "integer", "minimum": 1 }
                },
                "required": ["project", "id"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "item_reopen",
            "Reopen a parked or dropped planning item back to `open`.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string", "description": "Item ID." },
                    "note": { "type": "string", "description": "Optional note recorded in item history." },
                    "version": { "type": "integer", "minimum": 1 }
                },
                "required": ["project", "id"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "item_promote",
            "Promote a lead or papercut into a queued Nucleus task. For ordinary items in multi-repo projects, pass `repository` (`owner/repo` from `projects_list`). Pass `complexity` for papercuts or to override an ordinary lead's complexity. Sequenced leads use their current assessed promotion fence and repository automatically.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "id": { "type": "string", "description": "Item ID to promote." },
                    "repository": { "type": "string", "description": "Optional registered repository origin (`owner/repo`)." },
                    "complexity": {
                        "type": "string",
                        "enum": ["very_low", "low", "medium", "high", "very_high"],
                        "description": "Task complexity level."
                    },
                    "version": { "type": "integer", "minimum": 1, "description": "Optional expected item version fence." },
                    "sequence": {
                        "type": "object",
                        "properties": {
                            "lane": { "type": "string" },
                            "fence": sequence_fence(),
                            "assessmentId": { "type": "string" }
                        },
                        "required": ["lane", "fence", "assessmentId"],
                        "additionalProperties": false
                    }
                },
                "required": ["project", "id"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "decision_add",
            "Raise a decision for the operator with a question and discrete labeled options. Does not grant authority to answer operator decisions.",
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "question": { "type": "string", "description": "Context, trade-offs, and recommendation for the operator." },
                    "options": {
                        "type": "array",
                        "minItems": 2,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "description": "Short machine-readable option key." },
                                "label": { "type": "string", "description": "Human-readable choice description." }
                            },
                            "required": ["id", "label"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["project", "question", "options"],
                "additionalProperties": false
            }),
            false,
        ),
    ]
}

#[expect(
    clippy::too_many_lines,
    reason = "declarative JSON Schema catalog for task control tools"
)]
fn task_control_tools() -> Vec<Value> {
    vec![
        tool(
            "task_add",
            &format!(
                "Admit a new task directly into a registered project repository without local filesystem access. {BRIEF_GUIDANCE}"
            ),
            json!({
                "type": "object",
                "properties": {
                    "project": project_prop(),
                    "brief": { "type": "string", "description": BRIEF_GUIDANCE },
                    "lane": { "type": "string", "description": "Optional lane key. Links the task to the current phase when the lane has a runway." },
                    "repository": { "type": "string", "description": "Optional registered repository origin (`owner/repo`); required when the project has multiple repositories." },
                    "id": { "type": "string", "description": "Optional explicit task ID (auto-generated when omitted)." },
                    "reference": { "type": "string", "description": "Optional human-readable reference string." },
                    "review": {
                        "type": "object",
                        "description": "Optional existing pull request for review-entry tasks.",
                        "properties": {
                            "url": { "type": "string" },
                            "head": { "type": "string", "description": "Full 40-hex commit SHA." }
                        },
                        "required": ["url", "head"],
                        "additionalProperties": false
                    },
                    "planningCommit": {
                        "type": "string",
                        "description": "Optional 40-hex commit SHA for lane-backed report-only tasks."
                    },
                    "manifest": {
                        "type": "object",
                        "description": "Versioned item manifest for a brief with queue.batch.",
                        "properties": {
                            "version": { "type": "integer", "const": 1 },
                            "items": {
                                "type": "array",
                                "minItems": 1,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "id": { "type": "string" },
                                        "shardKey": { "type": ["string", "null"] },
                                        "payload": {}
                                    },
                                    "required": ["id", "payload"],
                                    "additionalProperties": false
                                }
                            }
                        },
                        "required": ["version", "items"],
                        "additionalProperties": false
                    }
                },
                "required": ["project", "brief"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_move",
            "Move a task to a target lifecycle phase. When moving a task to `working` (or returning a report/blocked/error task to work), pass `instruction` with guidance for the worker.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "shard": { "type": "integer", "minimum": 0, "description": "Batch shard index." },
                    "phase": {
                        "type": "string",
                        "enum": ["queued", "working", "reviewing", "merging", "closing", "done", "cancelled"]
                    },
                    "instruction": {
                        "type": "string",
                        "description": "Worker guidance when moving to `working`."
                    }
                },
                "required": ["task", "phase"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_answer",
            "Answer a planner-level open question on a task (`work`, `retry`, `extend`, or `accept`). Operator-only Inbox questions cannot be answered over MCP. Check `task_next` first for the required `answerForm`.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "shard": { "type": "integer", "minimum": 0, "description": "Batch shard index." },
                    "kind": {
                        "type": "string",
                        "enum": ["work", "retry", "extend", "accept"],
                        "description": "Answer form matching `task_next.answerForm`."
                    },
                    "text": { "type": "string", "description": "Required when `kind` is `work`." },
                    "head": { "type": "string", "description": "Full 40-hex SHA; required when `kind` is `accept`." },
                    "reason": { "type": "string", "description": "Nonblank acceptance reason; required when `kind` is `accept`." }
                },
                "required": ["task", "kind"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_amend",
            &format!(
                "Amend a task's held brief. Optional `briefVersion` fences against concurrent brief edits. {BRIEF_GUIDANCE}"
            ),
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "brief": { "type": "string", "description": "Full replacement brief Markdown including YAML frontmatter." },
                    "briefVersion": { "type": "integer", "minimum": 1, "description": "Optional current `brief.version` from `task_get`." }
                },
                "required": ["task", "brief"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_hold",
            "Place a hold on a task with a human-readable reason, pausing automatic dispatch and progression.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "reason": { "type": "string", "description": "Why the task is held." }
                },
                "required": ["task", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_release",
            "Release a task hold (or planner-owned brief merge hold when authorized). Cannot override an operator-owned merge hold.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop()
                },
                "required": ["task"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_cancel",
            "Cancel a task and stop any further progression.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop()
                },
                "required": ["task"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_promote",
            "Promote a task's queue priority to `promoted`. Version-fenced: pass `version` from `task_get` or `task_next`.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "version": { "type": "integer", "minimum": 1, "description": "Current task version fence." }
                },
                "required": ["task", "version"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_demote",
            "Demote a promoted task's queue priority back to `normal`. Version-fenced: pass `version` from `task_get` or `task_next`.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "version": { "type": "integer", "minimum": 1, "description": "Current task version fence." }
                },
                "required": ["task", "version"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_recheck",
            "Request an immediate fresh forge/host observation pass for a task. Version-fenced: pass `version` from `task_get` or `task_next`.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "shard": { "type": "integer", "minimum": 0, "description": "Batch shard index." },
                    "version": { "type": "integer", "minimum": 1, "description": "Current task version fence." }
                },
                "required": ["task", "version"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_done",
            "Close an unfinished ordinary brief task as `done` without a PR after Nucleus verifies there is no open PR or ahead branch.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "reason": { "type": "string", "description": "Nonblank reason explaining why the work is complete without a PR." }
                },
                "required": ["task", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_complete",
            "Accept a delivered report-only task (`report_ready`) against its exact delivered artifact. Version-fenced: pass `version` and `artifact` from `task_get`.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "version": { "type": "integer", "minimum": 1, "description": "Current task version fence." },
                    "artifact": {
                        "type": "object",
                        "properties": {
                            "key": { "type": "string" },
                            "version": { "type": "integer", "minimum": 1 },
                            "digest": { "type": "string" }
                        },
                        "required": ["key", "version", "digest"],
                        "additionalProperties": false
                    },
                    "reason": { "type": "string", "description": "Nonblank acceptance reason." }
                },
                "required": ["task", "version", "artifact", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_set_dependencies",
            "Set or replace a task's dispatch prerequisites (`dependsOn`). Version-fenced: pass `version` from `task_get` or `task_next`.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "version": { "type": "integer", "minimum": 1, "description": "Current task version fence." },
                    "dependsOn": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Prerequisite task references or IDs (empty array clears dependencies)."
                    }
                },
                "required": ["task", "version", "dependsOn"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "task_set_prerequisite_wait",
            "Place a task in a prerequisite wait on one or more tasks with a reason. Version-fenced: pass `version` from `task_get` or `task_next`.",
            json!({
                "type": "object",
                "properties": {
                    "task": task_prop(),
                    "version": { "type": "integer", "minimum": 1, "description": "Current task version fence." },
                    "waitsFor": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Task references or IDs this task must wait for."
                    },
                    "reason": { "type": "string", "description": "Reason for the prerequisite wait (1-4000 chars)." }
                },
                "required": ["task", "version", "waitsFor", "reason"],
                "additionalProperties": false
            }),
            false,
        ),
    ]
}
