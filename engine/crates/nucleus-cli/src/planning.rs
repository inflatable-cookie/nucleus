use std::{io, path::PathBuf};

use clap::{Args, Subcommand};
use nucleus_core::{AuthorDeclaration, Head, profiles::Complexity};
use nucleus_store::Projects;
use nucleus_store::planning::{DecisionInput, DecisionOption, MAX_TEXT_BYTES, PlanLane, valid_key};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

use super::{Result, read_with_limit, stdin_brief};

#[derive(Subcommand)]
pub(super) enum PlannerMessageAction {
    /// Create a named MCP client token (shown once).
    #[command(name = "mcp.token.create")]
    McpTokenCreate { name: String },
    /// List MCP client token metadata.
    #[command(name = "mcp.token.list")]
    McpTokenList,
    /// Revoke an MCP client token by ID or active name.
    #[command(name = "mcp.token.revoke")]
    McpTokenRevoke { id_or_name: String },
    /// Queue an informational notice for a project planner, or all project planners.
    Tell {
        /// A project ID, a project name, or all.
        project: String,
        /// The message, quoted if it contains spaces.
        text: String,
        /// Include another project by ID or name. Repeat for multiple projects.
        #[arg(long = "project")]
        additional_projects: Vec<String>,
    },
    /// Reply to a delivered message with the handle from its Reply line.
    Reply {
        /// The handle from the message, such as r6e39f1a.
        handle: String,
        /// The reply, quoted if it contains spaces. Use - to read it from stdin.
        text: String,
    },
    /// Receive new project messages in this verified planner thread.
    #[command(name = "planner.claim")]
    PlannerClaim,
}

#[derive(Subcommand)]
pub(super) enum ProjectAction {
    /// Archive a project. Use only when the user has asked for it.
    #[command(name = "project.archive")]
    ProjectArchive {
        /// Project key or display name.
        project: String,
        /// Why the project is being archived.
        #[arg(long)]
        reason: String,
    },
    /// Restore an archived project. Use only when the user has asked for it.
    #[command(name = "project.restore")]
    ProjectRestore {
        /// Project key or display name.
        project: String,
        /// Why the project is being restored.
        #[arg(long)]
        reason: String,
    },
    /// Read the project registry and the revision needed to edit it.
    #[command(name = "projects.get")]
    ProjectsGet,
    /// Update one project registration. Use only on the operator's instruction.
    ///
    /// Read one project object from stdin, in the shape of an entry from
    /// projects.get. Keep the existing repositories in order. To re-register
    /// a removed origin, append its origin, path and base without T3 bindings.
    #[command(name = "project.update", verbatim_doc_comment)]
    ProjectUpdate {
        /// Stable project ID, as shown by projects.get.
        project: String,
        /// The revision from projects.get.
        revision: String,
        /// Why the operator asked for the update.
        #[arg(long)]
        reason: String,
    },
    /// Move a registered repository to an active project on the operator's instruction.
    #[command(name = "project.reassign")]
    ProjectReassign {
        /// Registered GitHub origin (owner/repo).
        origin: String,
        /// Destination project ID from projects.get.
        to_project: String,
        /// The revision from projects.get.
        revision: String,
        /// Why the operator asked for the move.
        #[arg(long)]
        reason: String,
    },
    /// Clear a project's planner claim on the operator's instruction.
    #[command(name = "project.clear-planner")]
    ProjectClearPlanner {
        /// Stable project ID, as shown by projects.get.
        project: String,
        /// The revision from projects.get.
        revision: String,
        /// Why the operator asked to clear the claim.
        #[arg(long)]
        reason: String,
    },
    /// Preview open-task blockers and the confirmation digest that project.remove needs.
    #[command(name = "project.remove-preview")]
    ProjectRemovePreview {
        /// Stable project ID, as shown by projects.get.
        project: String,
    },
    /// Remove a project and its planning records on the operator's instruction.
    #[command(name = "project.remove")]
    ProjectRemove {
        /// Stable project ID, as shown by projects.get.
        project: String,
        /// The confirmation digest from project.remove-preview.
        digest: String,
        /// Why the operator asked to remove the project.
        #[arg(long)]
        reason: String,
    },
}

#[derive(Subcommand)]
pub(super) enum SettingsAction {
    /// Read the Dispatch settings and the revision that dispatch.set needs.
    #[command(name = "dispatch.get")]
    DispatchGet,
    /// Change Dispatch settings. Use only on the operator's instruction.
    ///
    /// Reads a JSON object from stdin naming the fields to replace: mode, usage,
    /// usageUntilMs, heavySlots, totalSlots, projectDefaultSlots,
    /// projectSlotOverrides, threadRetentionDays, threadRetentionIntervalHours
    /// and plannerModel. Each named field is replaced whole, so send every
    /// project override you want to keep.
    #[command(name = "dispatch.set", verbatim_doc_comment)]
    DispatchSet {
        /// The revision from dispatch.get.
        revision: String,
        /// Why the settings are being changed.
        #[arg(long)]
        reason: String,
    },
    /// Read the Hosts settings, active endpoint and the revision that hosts.set needs.
    #[command(name = "hosts.get")]
    HostsGet,
    /// Change Hosts settings. Use only on the operator's instruction.
    ///
    /// Reads a JSON object from stdin naming the fields to replace: t3 (null or
    /// {"endpoint", "credentialRef"}). The endpoint must be a loopback HTTP or
    /// HTTPS URL without credentials, a path or a query; credentialRef must be
    /// an environment variable key, never a secret value.
    #[command(name = "hosts.set", verbatim_doc_comment)]
    HostsSet {
        /// The revision from hosts.get (settings.revision).
        revision: String,
        /// Why the settings are being changed.
        #[arg(long)]
        reason: String,
    },
    /// Read the Storage settings, active roots and the revision that storage.set needs.
    #[command(name = "storage.get")]
    StorageGet,
    /// Change Storage settings. Use only on the operator's instruction.
    ///
    /// Reads a JSON object from stdin naming the fields to replace: enabled,
    /// placement ("internal" or "barge"), workRoot, scratchRoot, buildsRoot,
    /// logRoot and retention ({"keepNewest", "maxAgeDays"}). Each named field is
    /// replaced whole. Changes are staged for the next start; active roots stay
    /// pinned until then.
    #[command(name = "storage.set", verbatim_doc_comment)]
    StorageSet {
        /// The revision from storage.get (settings.revision).
        revision: String,
        /// Why the settings are being changed.
        #[arg(long)]
        reason: String,
    },
    /// Read the board pairing revision that board.revoke needs.
    #[command(name = "board.revoke-preview")]
    BoardRevokePreview,
    /// Revoke all board sessions, pending links and codes. Use only on the operator's instruction.
    #[command(name = "board.revoke")]
    BoardRevoke {
        /// The revision from board.revoke-preview.
        revision: String,
        /// The operator's reason for disconnecting every paired device.
        #[arg(long)]
        reason: String,
    },
}

#[derive(Subcommand)]
pub(super) enum ProfileAction {
    /// Read Profiles settings and the revision that profiles.set needs.
    #[command(name = "profiles.get")]
    ProfilesGet,
    /// Change Profiles settings. Use only on the operator's instruction.
    ///
    /// Read a JSON object from stdin with profiles, pausedGroups or both.
    /// Each supplied list replaces the whole list at that revision.
    #[command(name = "profiles.set", verbatim_doc_comment)]
    ProfilesSet {
        /// The revision from profiles.get.
        revision: String,
        /// Why the settings are being changed.
        #[arg(long)]
        reason: String,
    },
    /// Read active provider deadlines in Unix milliseconds and their fallback groups.
    #[command(name = "profiles.pauses")]
    ProfilesPauses,
    /// Record a subscription's reset time. Use only on the operator's instruction.
    #[command(name = "profiles.pause")]
    ProfilesPause {
        /// The configured subscription group.
        group: String,
        /// The future reset time in Unix milliseconds.
        until_ms: u64,
        /// Why the provider pause is being recorded.
        #[arg(long)]
        reason: String,
    },
    /// Clear an estimated pause after a top-up. Use only on the operator's instruction.
    #[command(name = "profiles.clear-pause")]
    ProfilesClearPause {
        /// The subscription group listed in fallbackGroups by profiles.pauses.
        group: String,
        /// The exact deadline from limitedGroups, in Unix milliseconds.
        expected_until_ms: u64,
        /// Why the estimated pause can be cleared.
        #[arg(long)]
        reason: String,
    },
    /// List recent planner actions with their reasons and outcomes.
    #[command(name = "planner.actions")]
    PlannerActions,
}

#[derive(Subcommand)]
pub(super) enum CheckoutHoldAction {
    /// List your open checkout cleanup obligations, or read one task's record.
    #[command(name = "checkout.cleanup")]
    CheckoutCleanup {
        /// Task ID or public reference, such as repo#42.
        id: Option<String>,
    },
    /// Record how you dealt with a retained task checkout.
    #[command(name = "checkout.dispose")]
    CheckoutDispose {
        /// Task ID or public reference, such as repo#42.
        id: String,
        /// The obligationId from checkout.cleanup.
        #[arg(long)]
        obligation_id: i64,
        /// What happened to the files.
        #[arg(long)]
        reason: String,
        /// Where the retained work can be found.
        #[arg(long, required_unless_present = "removed", conflicts_with = "removed")]
        retained_at: Option<String>,
        /// Confirm the files were removed.
        #[arg(long)]
        removed: bool,
    },
    /// Release an operator-owned merge hold. Use only on the operator's instruction.
    #[command(name = "merge-hold.release")]
    MergeHoldRelease {
        /// Task ID or public reference, such as repo#42.
        id: String,
        /// The current task version from next.
        #[arg(long)]
        version: i64,
        /// The current merge hold identity from next (mergeHold.id).
        #[arg(long)]
        hold_id: String,
        /// Why the operator instructed releasing this merge hold.
        #[arg(long)]
        reason: String,
    },
    /// Amend a brief to remove or replace an operator-owned merge hold.
    /// Read the replacement brief from stdin. Use only on the operator's instruction.
    #[command(name = "merge-hold.amend")]
    MergeHoldAmend {
        /// Task ID or public reference, such as repo#42.
        id: String,
        /// The current task version from next.
        #[arg(long)]
        version: i64,
        /// The current merge hold identity from next (mergeHold.id).
        #[arg(long)]
        hold_id: String,
        /// Why the operator instructed changing this merge hold.
        #[arg(long)]
        reason: String,
        /// Optional current brief version for optimistic concurrency.
        #[arg(long)]
        brief_version: Option<u64>,
    },
}

#[derive(Subcommand)]
pub(super) enum PlanLaneAction {
    /// Read the project's plan and lane documents.
    #[command(name = "plan.get")]
    PlanGet { project: Option<String> },
    /// Replace the ordered plan. Read a JSON array of lane entries from stdin.
    #[command(
        name = "plan.set",
        override_usage = "nucleus plan.set [OPTIONS] [PROJECT] <VERSION>"
    )]
    PlanSet {
        #[arg(required = true, num_args = 1..=2, hide = true)]
        args: Vec<String>,
    },
    /// Read the report lane using the current run's ticket.
    #[command(name = "lane.get")]
    LaneGet {
        project: String,
        key: String,
        #[arg(long)]
        ticket: PathBuf,
    },
    /// Create or edit a lane. Read its Markdown from stdin. Use version 0 to create.
    #[command(
        name = "lane.put",
        override_usage = "nucleus lane.put [PROJECT] <KEY> <VERSION> <TITLE> <AIM> [--runway <PATH>]\n       nucleus lane.put <PROJECT> <KEY> <VERSION> --ticket <PATH>"
    )]
    LanePut {
        #[arg(required = true, num_args = 1..=5, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        ticket: Option<PathBuf>,
        /// Read the upcoming runway from a JSON array file.
        #[arg(long, conflicts_with = "ticket", value_name = "PATH")]
        runway: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(super) enum RunwayCommand {
    /// Read a lane's runway, state and history.
    #[command(name = "lane.runway.get")]
    Get {
        #[arg(required = true, num_args = 1..=2, value_names = ["PROJECT_OR_LANE", "LANE"])]
        args: Vec<String>,
    },
    /// Replace the upcoming runway with a JSON array on stdin.
    #[command(name = "lane.runway.set")]
    Set {
        #[arg(required = true, num_args = 1..=2, value_names = ["PROJECT_OR_LANE", "LANE"])]
        args: Vec<String>,
    },
    /// Mark the current phase done and advance.
    #[command(name = "lane.phase.done")]
    PhaseDone {
        #[arg(required = true, num_args = 1..=2, value_names = ["PROJECT_OR_LANE", "LANE"])]
        args: Vec<String>,
    },
    /// Pause the runway at its current position.
    #[command(name = "lane.pause")]
    Pause {
        #[arg(required = true, num_args = 1..=2, value_names = ["PROJECT_OR_LANE", "LANE"])]
        args: Vec<String>,
    },
    /// Activate, unpause or pass the current operator gate.
    #[command(name = "lane.resume")]
    Resume {
        #[arg(required = true, num_args = 1..=2, value_names = ["PROJECT_OR_LANE", "LANE"])]
        args: Vec<String>,
        /// The operator's exact words approving passage through the current gate.
        #[arg(long, value_name = "QUOTE")]
        relayed: Option<String>,
    },
}

#[derive(Subcommand)]
pub(super) enum SequenceStepAction {
    /// Append a step from JSON on stdin.
    #[command(name = "lane.sequence.step.append")]
    Append {
        #[arg(required = true, num_args = 2..=3)]
        args: Vec<String>,
        #[arg(long, default_value = "Sequence step appended")]
        reason: String,
    },
    /// Insert a step before an existing step, reading JSON from stdin.
    #[command(name = "lane.sequence.step.insert")]
    Insert {
        #[arg(required = true, num_args = 3..=4)]
        args: Vec<String>,
        #[arg(long, default_value = "Sequence step inserted")]
        reason: String,
    },
    /// Remove a pending step.
    #[command(name = "lane.sequence.step.remove")]
    Remove {
        #[arg(required = true, num_args = 3..=4)]
        args: Vec<String>,
        #[arg(long, default_value = "Sequence step removed")]
        reason: String,
    },
}

#[derive(Subcommand)]
pub(super) enum SequenceEditAction {
    /// Read a lane's ordered sequence.
    #[command(name = "lane.sequence.get")]
    LaneSequenceGet {
        #[arg(required = true, num_args = 1..=2)]
        args: Vec<String>,
    },
    /// Replace the upcoming sequence with a JSON array on stdin.
    #[command(name = "lane.sequence.set")]
    LaneSequenceSet {
        #[arg(required = true, num_args = 2..=3)]
        args: Vec<String>,
        #[arg(long, default_value = "Sequence revised")]
        reason: String,
    },
    #[command(flatten)]
    SequenceStep(SequenceStepAction),
    /// Record a lead assessment from JSON on stdin.
    #[command(name = "lane.sequence.assess")]
    LaneSequenceAssess {
        #[arg(required = true, num_args = 2..=3)]
        args: Vec<String>,
    },
    /// Assess and promote one authorized stage from JSON on stdin.
    #[command(name = "lane.sequence.promote-stage")]
    LaneSequencePromoteStage {
        #[arg(required = true, num_args = 1..=2)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
pub(super) enum SequenceControlAction {
    /// Retired: always refuses. Discuss the checkpoint in the planner thread, then run lane.sequence.authorize.
    #[command(name = "lane.sequence.handoff")]
    SequenceHandoff {
        #[arg(required = true, num_args = 1..=2)]
        args: Vec<String>,
    },
    /// Record the operator's answer to a legacy Inbox sequence check-in.
    #[command(
        name = "lane.checkin.answer",
        override_usage = "nucleus lane.checkin.answer [PROJECT] <ID> <OPTION> --reason TEXT [--relayed TEXT]"
    )]
    CheckinAnswer {
        #[arg(required = true, num_args = 2..=3, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        reason: String,
        /// The operator's exact words when the asking planner records the answer.
        #[arg(long)]
        relayed: Option<String>,
    },
    /// Acknowledge a sequence wakeup after handling it.
    #[command(name = "lane.wakeup.acknowledge")]
    WakeupAcknowledge {
        #[arg(required = true, num_args = 1..=2)]
        args: Vec<String>,
    },
    /// Record operator authorization through the next checkpoint. With --relayed, this also passes an open planner-thread check-in.
    #[command(name = "lane.sequence.authorize")]
    SequenceAuthorize {
        #[arg(required = true, num_args = 2..=3)]
        args: Vec<String>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        relayed: Option<String>,
        /// The step the open check-in reports. Required to pass a check-in.
        #[arg(long)]
        start_step_id: Option<String>,
        /// The material drift wakeup the operator has reviewed and acknowledged.
        #[arg(long)]
        drift_wakeup_id: Option<String>,
    },
    /// Revoke the active authorization.
    #[command(name = "lane.sequence.revoke")]
    SequenceRevoke {
        #[arg(required = true, num_args = 2..=3)]
        args: Vec<String>,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        relayed: Option<String>,
        #[arg(skip)]
        authorization_id: Option<String>,
    },
    /// Set a lane's status. A closed lane requires a note.
    #[command(
        name = "lane.status",
        override_usage = "nucleus lane.status [OPTIONS] [PROJECT] <KEY> <STATUS>"
    )]
    Status {
        #[arg(required = true, num_args = 1..=3, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand)]
pub(super) enum MilestoneEditAction {
    /// List milestones for a project.
    #[command(name = "milestone.list")]
    List { project: Option<String> },
    /// Read one milestone by ID.
    #[command(
        name = "milestone.get",
        override_usage = "nucleus milestone.get [PROJECT] <ID>"
    )]
    Get {
        #[arg(required = true, num_args = 1..=2, hide = true)]
        args: Vec<String>,
    },
    /// Create a draft milestone from JSON on stdin.
    #[command(name = "milestone.add")]
    Add {
        project: Option<String>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Replace a draft milestone's editable fields from JSON on stdin.
    #[command(
        name = "milestone.edit",
        override_usage = "nucleus milestone.edit [OPTIONS] [PROJECT] <ID> <REVISION>"
    )]
    Edit {
        #[arg(required = true, num_args = 2..=3, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Attach a lane to a draft milestone.
    #[command(
        name = "milestone.lane.add",
        override_usage = "nucleus milestone.lane.add [OPTIONS] [PROJECT] <ID> <REVISION> <LANE>"
    )]
    LaneAdd {
        #[arg(required = true, num_args = 3..=4, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Remove an active lane from a draft milestone with a reason.
    #[command(
        name = "milestone.lane.remove",
        override_usage = "nucleus milestone.lane.remove [OPTIONS] [PROJECT] <ID> <REVISION> <LANE> --reason TEXT"
    )]
    LaneRemove {
        #[arg(required = true, num_args = 3..=4, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        request_id: Option<String>,
    },
}

#[derive(Subcommand)]
pub(super) enum MilestoneLifecycleAction {
    /// Reopen an open or `qa_failed` milestone to draft, keeping its members.
    #[command(
        name = "milestone.reopen",
        override_usage = "nucleus milestone.reopen [OPTIONS] [PROJECT] <ID> <REVISION> --reason TEXT"
    )]
    Reopen {
        #[arg(required = true, num_args = 2..=3, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Activate a draft milestone.
    #[command(
        name = "milestone.activate",
        override_usage = "nucleus milestone.activate [OPTIONS] [PROJECT] <ID> <REVISION>"
    )]
    Activate {
        #[arg(required = true, num_args = 2..=3, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Cancel a draft, open, or `qa_failed` milestone with a reason.
    #[command(
        name = "milestone.cancel",
        override_usage = "nucleus milestone.cancel [OPTIONS] [PROJECT] <ID> <REVISION> --reason TEXT"
    )]
    Cancel {
        #[arg(required = true, num_args = 2..=3, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Close or redirect a milestone waiting in `check_in` after operator conversation.
    #[command(
        name = "milestone.close",
        override_usage = "nucleus milestone.close [OPTIONS] [PROJECT] <ID> <REVISION> --reason TEXT"
    )]
    Close {
        #[arg(required = true, num_args = 2..=3, hide = true)]
        args: Vec<String>,
        /// Required for `release` (`release_approved`, `held`, `redirected`); defaults to `checked` for `checkpoint`.
        #[arg(long)]
        outcome: Option<String>,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        relayed: Option<String>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// List unresolved milestone wakeups for a project.
    #[command(name = "milestone.wakeups")]
    Wakeups { project: Option<String> },
    /// Acknowledge a milestone wakeup after handling it.
    #[command(
        name = "milestone.wakeup.acknowledge",
        override_usage = "nucleus milestone.wakeup.acknowledge [PROJECT] <ID>"
    )]
    WakeupAcknowledge {
        #[arg(required = true, num_args = 1..=2, hide = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
pub(super) enum ItemAction {
    /// List leads and papercuts with their current states.
    #[command(name = "item.list")]
    ItemList { project: Option<String> },
    /// Add a lead or papercut. Read the Markdown body from stdin.
    #[command(
        name = "item.add",
        override_usage = "nucleus item.add [OPTIONS] [PROJECT] <KIND> <TITLE>"
    )]
    ItemAdd {
        #[arg(required = true, num_args = 1..=3, hide = true)]
        args: Vec<String>,
        #[arg(long = "lane")]
        lanes: Vec<String>,
    },
    /// Replace an item's title, body and lanes. Read the Markdown body from stdin.
    #[command(
        name = "item.edit",
        override_usage = "nucleus item.edit [OPTIONS] [PROJECT] <ID> <TITLE>"
    )]
    ItemEdit {
        #[arg(required = true, num_args = 1..=3, hide = true)]
        args: Vec<String>,
        #[arg(long = "lane")]
        lanes: Vec<String>,
    },
    /// Park a lead or papercut with a reason.
    #[command(
        name = "item.park",
        override_usage = "nucleus item.park [OPTIONS] [PROJECT] <ID> <REASON>"
    )]
    ItemPark {
        #[arg(required = true, num_args = 1..=3, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        revisit_at: Option<String>,
    },
    /// Drop a lead or papercut. A promoted one drops only after its task is Cancelled.
    #[command(
        name = "item.drop",
        override_usage = "nucleus item.drop [OPTIONS] [PROJECT] <ID>"
    )]
    ItemDrop {
        #[arg(required = true, num_args = 1..=2, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long, value_parser = ["completed", "deprecated"], default_value = "deprecated")]
        disposition: String,
    },
    /// Reopen a parked or dropped lead or papercut.
    #[command(
        name = "item.reopen",
        override_usage = "nucleus item.reopen [OPTIONS] [PROJECT] <ID>"
    )]
    ItemReopen {
        #[arg(required = true, num_args = 1..=2, hide = true)]
        args: Vec<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        version: Option<i64>,
    },
    /// Admit a task from an item's current body.
    #[command(
        name = "item.promote",
        override_usage = "nucleus item.promote [OPTIONS] [PROJECT] <ID>"
    )]
    ItemPromote {
        #[arg(required = true, num_args = 1..=2, hide = true)]
        args: Vec<String>,
        /// Complexity for a papercut. Leads name it in the brief.
        #[arg(long, value_parser = parse_complexity)]
        complexity: Option<Complexity>,
        /// Registered owner/repo to use for the task.
        #[arg(long, value_name = "OWNER/REPO")]
        repository: Option<String>,
        /// Explicitly check a sequence promotion fence supplied as JSON on stdin.
        #[arg(long)]
        sequence: bool,
    },
    /// Admit a task directly. Read the brief from stdin.
    #[command(name = "task.add")]
    TaskAdd(Box<TaskAddArgs>),
}

#[derive(Args)]
pub(super) struct TaskAddArgs {
    /// Project key or display name. Defaults to the caller's T3 project.
    project: Option<String>,
    #[arg(long)]
    repository: Option<String>,
    /// Lane key for the task. Uses its current phase when it has a runway.
    #[arg(long)]
    lane: Option<String>,
    #[arg(long)]
    id: Option<String>,
    #[arg(long)]
    reference: Option<String>,
    /// Review an existing GitHub PR at its expected head.
    #[arg(long, num_args = 2, value_names = ["PR_URL", "HEAD"])]
    review: Vec<String>,
    /// Read the external author declaration as JSON.
    #[arg(long, requires = "review", value_name = "FILE")]
    author_declaration: Option<PathBuf>,
    /// Read a batch manifest as JSON.
    #[arg(long, conflicts_with_all = ["review", "planning_commit"], value_name = "PATH")]
    manifest: Option<PathBuf>,
    /// Match this exact published integration tip at report-only admission.
    #[arg(long)]
    planning_commit: Option<Head>,
}

#[derive(Subcommand)]
pub(super) enum DecisionAction {
    /// List operator decisions.
    #[command(name = "decision.list")]
    List {
        project: Option<String>,
        #[arg(long)]
        pending: bool,
    },
    /// Ask the operator a question. Pass each option as --option id=label.
    #[command(
        name = "decision.add",
        override_usage = "nucleus decision.add [OPTIONS] [PROJECT] <QUESTION>"
    )]
    Add {
        #[arg(required = true, num_args = 1..=2, hide = true)]
        args: Vec<String>,
        #[arg(long = "option", required = true, value_parser = decision_option)]
        options: Vec<DecisionOption>,
    },
    /// Answer an Inbox decision on the operator's instruction, or relay their exact words.
    #[command(name = "decision.answer")]
    Answer {
        project: String,
        id: String,
        #[arg(required_unless_present = "answer")]
        option_id: Option<String>,
        /// Free-text answer to an ordinary decision. Task decisions need an exact option ID.
        #[arg(long, conflicts_with = "option_id", requires = "answer_source")]
        answer: Option<String>,
        #[arg(long)]
        note: Option<String>,
        /// The operator's exact words in the asking planner's chat.
        #[arg(long, group = "answer_source")]
        relayed: Option<String>,
        /// Why the operator instructed you to record this answer. Use only on their instruction.
        #[arg(long, group = "answer_source", conflicts_with = "note")]
        reason: Option<String>,
    },
}

#[derive(Subcommand)]
pub(super) enum Action {
    #[command(flatten)]
    PlannerMessage(PlannerMessageAction),
    #[command(flatten)]
    Project(ProjectAction),
    #[command(flatten)]
    Settings(SettingsAction),
    #[command(flatten)]
    Profile(ProfileAction),
    #[command(flatten)]
    CheckoutHold(CheckoutHoldAction),
    #[command(flatten)]
    PlanLane(PlanLaneAction),
    #[command(flatten)]
    Runway(RunwayCommand),
    #[command(flatten)]
    SequenceEdit(SequenceEditAction),
    #[command(flatten)]
    SequenceControl(SequenceControlAction),
    #[command(flatten)]
    MilestoneEdit(MilestoneEditAction),
    #[command(flatten)]
    MilestoneLifecycle(MilestoneLifecycleAction),
    #[command(flatten)]
    Item(ItemAction),
    #[command(flatten)]
    Decision(DecisionAction),
}

impl Action {
    pub(super) fn uses_ticket(&self) -> bool {
        matches!(
            self,
            Self::PlanLane(
                PlanLaneAction::LaneGet { .. }
                    | PlanLaneAction::LanePut {
                        ticket: Some(_),
                        ..
                    }
            )
        )
    }

    pub(super) async fn run_ticket(self) -> Result<()> {
        let (method, project, key, ticket, body) = match self {
            Self::PlanLane(PlanLaneAction::LaneGet {
                project,
                key,
                ticket,
            }) => (Method::GET, project, key, ticket, None),
            Self::PlanLane(PlanLaneAction::LanePut {
                args,
                ticket: Some(ticket),
                ..
            }) => {
                let [project, key, version]: [String; 3] = args.try_into().map_err(|_| {
                    "run-ticket lane.put requires PROJECT KEY VERSION and reads the Markdown from stdin"
                })?;
                let version = version.parse::<u64>()?;
                (
                    Method::PUT,
                    project,
                    key,
                    ticket,
                    Some(json!({"version": version, "document": stdin_text()?})),
                )
            }
            _ => return Err("use an authenticated report ticket".into()),
        };
        let suffix = format!("lanes/{}/{}", project_segment(&project)?, segment(&key)?);
        let response = super::run_ticket_request(&ticket, method, &suffix, body)?
            .send()
            .await?;
        let status = response.status();
        let result: Value = response.json().await?;
        if !status.is_success() {
            return Err(result["error"]
                .as_str()
                .unwrap_or("report lane operation failed")
                .to_owned()
                .into());
        }
        println!("{}", serde_json::to_string_pretty(&result)?);
        Ok(())
    }

    pub(super) fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::PlannerMessage(action) => action.request(),
            Self::Project(action) => action.request(),
            Self::Settings(action) => action.request(),
            Self::Profile(action) => action.request(),
            Self::CheckoutHold(action) => action.request(),
            Self::PlanLane(action) => action.request(),
            Self::Runway(action) => action.request(),
            Self::SequenceEdit(action) => action.request(),
            Self::SequenceControl(action) => action.request(),
            Self::MilestoneEdit(action) => action.request(),
            Self::MilestoneLifecycle(action) => action.request(),
            Self::Item(action) => action.request(),
            Self::Decision(action) => action.request(),
        }
    }
}

impl PlannerMessageAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        self.request_with_stdin(io::stdin().lock())
    }

    fn request_with_stdin(self, stdin: impl io::Read) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::McpTokenCreate { name } => Ok((
                Method::POST,
                "/v1/settings/mcp-tokens".into(),
                Some(json!({"name": name})),
            )),
            Self::McpTokenList => Ok((Method::GET, "/v1/settings/mcp-tokens".into(), None)),
            Self::McpTokenRevoke { id_or_name } => {
                let mut url = Url::parse("http://localhost/v1/settings/mcp-tokens/")?;
                url.path_segments_mut()
                    .map_err(|()| "invalid URL")?
                    .pop_if_empty()
                    .push(&id_or_name)
                    .push("revoke");
                Ok((Method::POST, url.path().to_owned(), None))
            }
            Self::Tell {
                project,
                text,
                additional_projects,
            } => {
                if project.trim() == "all" && !additional_projects.is_empty() {
                    return Err("use all or a list of projects".into());
                }
                let to = if project.starts_with('{') {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Route {
                        to: Reply,
                    }
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Reply {
                        reply: String,
                    }
                    let route: Route = serde_json::from_str(&project)?;
                    if !additional_projects.is_empty() {
                        return Err("a reply takes one recipient".into());
                    }
                    json!({ "reply": route.to.reply })
                } else if additional_projects.is_empty() {
                    json!(project)
                } else {
                    json!(
                        std::iter::once(project)
                            .chain(additional_projects)
                            .collect::<Vec<_>>()
                    )
                };
                let text = message_text(text, stdin)?;
                Ok((
                    Method::POST,
                    "/v1/planning/tell".into(),
                    Some(json!({"to": to, "text": text})),
                ))
            }
            Self::Reply { handle, text } => {
                let text = message_text(text, stdin)?;
                Ok(reply_request(&handle, &text))
            }
            Self::PlannerClaim => Ok((Method::POST, "/v1/planning/claim".into(), None)),
        }
    }
}

impl ProjectAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::ProjectArchive { project, reason } => Ok((
                Method::POST,
                planning_path(Some(&project), "archive")?,
                Some(json!({ "reason": reason })),
            )),
            Self::ProjectRestore { project, reason } => Ok((
                Method::POST,
                planning_path(Some(&project), "restore")?,
                Some(json!({ "reason": reason })),
            )),
            Self::ProjectsGet => Ok((Method::GET, "/v1/settings/projects".into(), None)),
            Self::ProjectUpdate {
                project,
                revision,
                reason,
            } => project_update_request(&project, &revision, &reason, io::stdin().lock()),
            Self::ProjectReassign {
                origin,
                to_project,
                revision,
                reason,
            } => Ok(project_edit_request(
                &revision,
                &reason,
                &json!({
                    "action": "reassign", "origin": origin, "toProject": to_project,
                }),
            )),
            Self::ProjectClearPlanner {
                project,
                revision,
                reason,
            } => Ok(project_edit_request(
                &revision,
                &reason,
                &json!({
                    "action": "clear-planner", "project": project,
                }),
            )),
            Self::ProjectRemovePreview { project } => {
                Ok((Method::GET, removal_path(&project)?, None))
            }
            Self::ProjectRemove {
                project,
                digest,
                reason,
            } => Ok((
                Method::POST,
                removal_path(&project)?,
                Some(json!({"digest": digest, "reason": reason})),
            )),
        }
    }
}

impl SettingsAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::DispatchGet => Ok((Method::GET, "/v1/settings/dispatch".into(), None)),
            Self::DispatchSet { revision, reason } => {
                settings_request("dispatch", &revision, &reason, io::stdin().lock())
            }
            Self::HostsGet => Ok((Method::GET, "/v1/settings/hosts".into(), None)),
            Self::HostsSet { revision, reason } => {
                settings_request("hosts", &revision, &reason, io::stdin().lock())
            }
            Self::StorageGet => Ok((Method::GET, "/v1/settings/storage".into(), None)),
            Self::StorageSet { revision, reason } => {
                settings_request("storage", &revision, &reason, io::stdin().lock())
            }
            Self::BoardRevokePreview => Ok((Method::GET, "/v1/planner/board/revoke".into(), None)),
            Self::BoardRevoke { revision, reason } => Ok((
                Method::POST,
                "/v1/planner/board/revoke".into(),
                Some(json!({"revision": revision, "reason": reason})),
            )),
        }
    }
}

impl ProfileAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::ProfilesGet => Ok((Method::GET, "/v1/settings/profiles".into(), None)),
            Self::ProfilesSet { revision, reason } => {
                settings_request("profiles", &revision, &reason, io::stdin().lock())
            }
            Self::ProfilesPauses => Ok((Method::GET, "/v1/settings/profiles/pauses".into(), None)),
            Self::ProfilesPause {
                group,
                until_ms,
                reason,
            } => Ok(pause_request("record", &group, until_ms, &reason)),
            Self::ProfilesClearPause {
                group,
                expected_until_ms,
                reason,
            } => Ok(pause_request(
                "clear_fallback",
                &group,
                expected_until_ms,
                &reason,
            )),
            Self::PlannerActions => Ok((Method::GET, "/v1/planner/actions".into(), None)),
        }
    }
}

impl CheckoutHoldAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::CheckoutCleanup { id } => {
                let path = if let Some(id) = id {
                    format!(
                        "/v1/planner/tasks/{}/checkout-cleanup",
                        super::task_segment(&id)?
                    )
                } else {
                    "/v1/planner/checkout-cleanup".into()
                };
                Ok((Method::GET, path, None))
            }
            Self::CheckoutDispose {
                id,
                obligation_id,
                reason,
                retained_at,
                ..
            } => {
                let disposition = retained_at.map_or_else(
                    || json!({"outcome": "removed"}),
                    |location| json!({"outcome": "retained", "location": location}),
                );
                Ok((
                    Method::POST,
                    format!(
                        "/v1/planner/tasks/{}/checkout-cleanup",
                        super::task_segment(&id)?
                    ),
                    Some(
                        json!({"obligationId": obligation_id, "reason": reason, "disposition": disposition}),
                    ),
                ))
            }
            Self::MergeHoldRelease {
                id,
                version,
                hold_id,
                reason,
            } => Ok((
                Method::POST,
                format!(
                    "/v1/planner/tasks/{}/merge-hold/release",
                    super::task_segment(&id)?
                ),
                Some(json!({
                    "version": version,
                    "holdId": hold_id,
                    "reason": reason,
                })),
            )),
            Self::MergeHoldAmend {
                id,
                version,
                hold_id,
                reason,
                brief_version,
            } => merge_hold_amend_request(
                &id,
                version,
                &hold_id,
                &reason,
                stdin_brief()?,
                brief_version,
            ),
        }
    }
}

impl PlanLaneAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        let (method, project, path, body) = match self {
            Self::PlanGet { project } => (Method::GET, project, "plan".into(), None),
            Self::PlanSet { args } => {
                let (project, [version]) = project_and_args(args)?;
                let version = version.parse::<u64>()?;
                let lanes: Vec<PlanLane> = serde_json::from_str(&stdin_text()?)?;
                (
                    Method::PUT,
                    project,
                    "plan".into(),
                    Some(json!({ "version": version, "lanes": lanes })),
                )
            }
            Self::LaneGet { .. } => return Err("use an authenticated report ticket".into()),
            Self::LanePut { args, runway, .. } => {
                let (project, [key, version, title, aim]) = project_and_args(args)?;
                let version = version.parse::<u64>()?;
                let mut body = json!({
                    "version": version, "title": title, "aim": aim, "document": stdin_text()?,
                });
                if let Some(path) = runway {
                    let text = stdin_text_from(std::fs::File::open(path)?)?;
                    body["runway"] = json!(serde_json::from_str::<Vec<Value>>(&text)?);
                }
                (
                    Method::PUT,
                    project,
                    format!("lanes/{}", segment(&key)?),
                    Some(body),
                )
            }
        };
        Ok((method, planning_path(project.as_deref(), &path)?, body))
    }
}

impl RunwayCommand {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        let (args, method, suffix, body) = match self {
            Self::Get { args } => (args, Method::GET, "", None),
            Self::Set { args } => {
                let runway = serde_json::from_str::<Vec<Value>>(&stdin_text()?)?;
                (args, Method::PUT, "", Some(json!(runway)))
            }
            Self::PhaseDone { args } => (args, Method::POST, "/phase-done", None),
            Self::Pause { args } => (args, Method::POST, "/pause", None),
            Self::Resume { args, relayed } => (
                args,
                Method::POST,
                "/resume",
                Some(json!({ "relayed": relayed })),
            ),
        };
        let (project, [key]) = project_and_args(args)?;
        let path = format!("lanes/{}/runway{suffix}", segment(&key)?);
        Ok((method, planning_path(project.as_deref(), &path)?, body))
    }
}

impl SequenceEditAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        let (method, project, path, body) = match self {
            Self::LaneSequenceGet { args } => {
                let (project, [key]) = project_and_args(args)?;
                (
                    Method::GET,
                    project,
                    format!("lanes/{}/sequence", segment(&key)?),
                    None,
                )
            }
            Self::LaneSequenceSet { args, reason } => {
                let (project, [key, revision]) = project_and_args(args)?;
                let revision = revision.parse::<u64>()?;
                let steps: Value = serde_json::from_str(&stdin_text()?)?;
                if !steps.is_array() {
                    return Err("sequence steps must be a JSON array".into());
                }
                (
                    Method::PUT,
                    project,
                    format!("lanes/{}/sequence", segment(&key)?),
                    Some(json!({"revision": revision, "steps": steps, "reason": reason})),
                )
            }
            Self::SequenceStep(edit) => match edit {
                SequenceStepAction::Append { args, reason } => {
                    sequence_step_request(args, &reason, "append")?
                }
                SequenceStepAction::Insert { args, reason } => {
                    sequence_step_request(args, &reason, "insert")?
                }
                SequenceStepAction::Remove { args, reason } => {
                    sequence_step_request(args, &reason, "remove")?
                }
            },
            Self::LaneSequenceAssess { args } => {
                let (project, [lane, lead]) = project_and_args(args)?;
                (
                    Method::POST,
                    project,
                    format!(
                        "lanes/{}/sequence/leads/{}/assessment",
                        segment(&lane)?,
                        segment(&lead)?
                    ),
                    Some(serde_json::from_str(&stdin_text()?)?),
                )
            }
            Self::LaneSequencePromoteStage { args } => {
                let (project, [lane]) = project_and_args(args)?;
                (
                    Method::POST,
                    project,
                    format!("lanes/{}/sequence/promote-stage", segment(&lane)?),
                    Some(serde_json::from_str(&stdin_text()?)?),
                )
            }
        };
        Ok((method, planning_path(project.as_deref(), &path)?, body))
    }
}

impl SequenceControlAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        let (method, project, path, body) = match self {
            Self::SequenceHandoff { args } => {
                let (project, [lane]) = project_and_args(args)?;
                (
                    Method::PUT,
                    project,
                    format!("lanes/{}/sequence/handoff", segment(&lane)?),
                    Some(serde_json::from_str(&stdin_text()?)?),
                )
            }
            Self::CheckinAnswer {
                args,
                reason,
                relayed,
            } => {
                let (project, [id, option]) = project_and_args(args)?;
                if !matches!(option.as_str(), "continue" | "redirect" | "pause")
                    || reason.trim().is_empty()
                {
                    return Err("use continue, redirect or pause with a nonblank reason".into());
                }
                (
                    Method::POST,
                    project,
                    format!("checkins/{}/answer", segment(&id)?),
                    Some(json!({"optionId": option, "reason": reason, "relayed": relayed})),
                )
            }
            Self::WakeupAcknowledge { args } => {
                let (project, [id]) = project_and_args(args)?;
                (
                    Method::POST,
                    project,
                    format!("lane-wakeups/{}/acknowledge", segment(&id)?),
                    None,
                )
            }
            Self::SequenceAuthorize {
                args,
                reason,
                relayed,
                start_step_id,
                drift_wakeup_id,
            } => {
                let (project, [key, revision]) = project_and_args(args)?;
                let mut body = json!({"revision": revision.parse::<u64>()?, "reason": reason, "relayed": relayed});
                if let Some(step) = start_step_id {
                    body["startStepId"] = Value::String(step);
                }
                if let Some(wakeup) = drift_wakeup_id {
                    body["driftWakeupId"] = Value::String(wakeup);
                }
                (
                    Method::POST,
                    project,
                    format!("lanes/{}/sequence/authorizations", segment(&key)?),
                    Some(body),
                )
            }
            Self::SequenceRevoke {
                args,
                reason,
                relayed,
                authorization_id,
            } => {
                let (project, [key, revision]) = project_and_args(args)?;
                let id = authorization_id.ok_or("active authorization was not resolved")?;
                (
                    Method::POST,
                    project,
                    format!(
                        "lanes/{}/sequence/authorizations/{}/revoke",
                        segment(&key)?,
                        segment(&id)?
                    ),
                    Some(
                        json!({"revision": revision.parse::<u64>()?, "reason": reason, "relayed": relayed}),
                    ),
                )
            }
            Self::Status { args, note } => {
                let (project, [key, status]) = project_and_args(args)?;
                if !matches!(status.as_str(), "open" | "done" | "dropped") {
                    return Err("lane status must be open, done or dropped".into());
                }
                (
                    Method::POST,
                    project,
                    format!("lanes/{}/status", segment(&key)?),
                    Some(json!({ "status": status, "note": note })),
                )
            }
        };
        Ok((method, planning_path(project.as_deref(), &path)?, body))
    }
}

impl MilestoneEditAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::List { project } => Ok((
                Method::GET,
                milestone_path(project.as_deref(), "milestones")?,
                None,
            )),
            Self::Get { args } => {
                let (project, [id]) = project_and_args(args)?;
                Ok((
                    Method::GET,
                    milestone_path(project.as_deref(), &format!("milestones/{}", segment(&id)?))?,
                    None,
                ))
            }
            Self::Add {
                project,
                request_id,
            } => milestone_add_request(project.as_deref(), request_id, io::stdin().lock()),
            Self::Edit { args, request_id } => {
                let (project, [id, revision]) = project_and_args(args)?;
                let revision = revision.parse::<i64>()?;
                let mut payload: Map<String, Value> = serde_json::from_str(&stdin_text()?)
                    .map_err(|_| "milestone edit input must be a JSON object")?;
                if let Some(existing) = payload.get("revision").and_then(Value::as_i64) {
                    if existing != revision {
                        return Err("stdin revision does not match command argument".into());
                    }
                } else {
                    payload.insert("revision".into(), json!(revision));
                }
                merge_milestone_request_id(&mut payload, request_id)?;
                Ok((
                    Method::PUT,
                    milestone_path(project.as_deref(), &format!("milestones/{}", segment(&id)?))?,
                    Some(Value::Object(payload)),
                ))
            }
            Self::LaneAdd { args, request_id } => {
                let (project, [id, revision, lane]) = project_and_args(args)?;
                let revision = revision.parse::<i64>()?;
                let body = with_optional_request_id(
                    json!({ "revision": revision, "lane": lane }),
                    request_id,
                );
                Ok((
                    Method::POST,
                    milestone_path(
                        project.as_deref(),
                        &format!("milestones/{}/lanes", segment(&id)?),
                    )?,
                    Some(body),
                ))
            }
            Self::LaneRemove {
                args,
                reason,
                request_id,
            } => {
                let (project, [id, revision, lane]) = project_and_args(args)?;
                let revision = revision.parse::<i64>()?;
                let body = with_optional_request_id(
                    json!({ "revision": revision, "reason": reason }),
                    request_id,
                );
                Ok((
                    Method::DELETE,
                    milestone_path(
                        project.as_deref(),
                        &format!("milestones/{}/lanes/{}", segment(&id)?, segment(&lane)?),
                    )?,
                    Some(body),
                ))
            }
        }
    }
}

fn milestone_post(
    args: Vec<String>,
    action: &str,
    reason: Option<String>,
    request_id: Option<String>,
) -> Result<(Method, String, Option<Value>)> {
    let (project, [id, revision]) = project_and_args(args)?;
    let revision = revision.parse::<i64>()?;
    let mut payload = json!({ "revision": revision });
    if let Some(reason) = reason {
        payload["reason"] = Value::String(reason);
    }
    Ok((
        Method::POST,
        milestone_path(
            project.as_deref(),
            &format!("milestones/{}/{action}", segment(&id)?),
        )?,
        Some(with_optional_request_id(payload, request_id)),
    ))
}

impl MilestoneLifecycleAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::Reopen {
                args,
                reason,
                request_id,
            } => milestone_post(args, "reopen", Some(reason), request_id),
            Self::Activate { args, request_id } => {
                milestone_post(args, "activate", None, request_id)
            }
            Self::Cancel {
                args,
                reason,
                request_id,
            } => milestone_post(args, "cancel", Some(reason), request_id),
            Self::Close {
                args,
                outcome,
                reason,
                relayed,
                request_id,
            } => {
                let (project, [id, revision]) = project_and_args(args)?;
                let revision = revision.parse::<i64>()?;
                if let Some(outcome) = outcome.as_deref()
                    && !matches!(
                        outcome,
                        "release_approved"
                            | "approve"
                            | "approve_release"
                            | "checked"
                            | "continue"
                            | "held"
                            | "hold"
                            | "redirected"
                            | "redirect"
                    )
                {
                    return Err(
                        "outcome must be release_approved, checked, held, or redirected".into(),
                    );
                }
                let mut payload = json!({ "revision": revision, "reason": reason });
                if let Some(outcome) = outcome {
                    payload["outcome"] = Value::String(outcome);
                }
                if let Some(relayed) = relayed {
                    payload["relayed"] = Value::String(relayed);
                }
                Ok((
                    Method::POST,
                    milestone_path(
                        project.as_deref(),
                        &format!("milestones/{}/close", segment(&id)?),
                    )?,
                    Some(with_optional_request_id(payload, request_id)),
                ))
            }
            Self::Wakeups { project } => Ok((
                Method::GET,
                milestone_path(project.as_deref(), "milestones/wakeups")?,
                None,
            )),
            Self::WakeupAcknowledge { args } => {
                let (project, [id]) = project_and_args(args)?;
                Ok((
                    Method::POST,
                    milestone_path(
                        project.as_deref(),
                        &format!("milestones/wakeups/{}/acknowledge", segment(&id)?),
                    )?,
                    None,
                ))
            }
        }
    }
}

impl TaskAddArgs {
    fn into_request(self) -> Result<(Method, Option<String>, String, Option<Value>)> {
        let manifest = self
            .manifest
            .map(|path| -> Result<Value> { Ok(serde_json::from_slice(&std::fs::read(path)?)?) })
            .transpose()?;
        let author_declaration = self
            .author_declaration
            .map(read_author_declaration)
            .transpose()?;
        let review = match self.review.as_slice() {
            [url, head] => Some(json!({"url": url, "head": head})),
            _ => None,
        };
        Ok((
            Method::POST,
            self.project,
            "tasks".into(),
            Some(json!({
                "id": self.id,
                "reference": self.reference,
                "repository": self.repository,
                "lane": self.lane,
                "brief": stdin_brief()?,
                "planningCommit": self.planning_commit,
                "manifest": manifest,
                "authorDeclaration": author_declaration,
                "review": review,
            })),
        ))
    }
}

impl ItemAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        let (method, project, path, body) = match self {
            Self::ItemList { project } => (Method::GET, project, "items".into(), None),
            Self::ItemAdd { args, lanes } => {
                let (project, [kind, title]) = project_and_args(args)?;
                if !matches!(kind.as_str(), "lead" | "papercut") {
                    return Err("item kind must be lead or papercut".into());
                }
                (
                    Method::POST,
                    project,
                    "items".into(),
                    Some(
                        json!({ "kind": kind, "title": title, "body": stdin_text()?, "lanes": lanes }),
                    ),
                )
            }
            Self::ItemEdit { args, lanes } => {
                let (project, [id, title]) = project_and_args(args)?;
                (
                    Method::PUT,
                    project,
                    format!("items/{}", segment(&id)?),
                    Some(json!({ "title": title, "body": stdin_text()?, "lanes": lanes })),
                )
            }
            Self::ItemPark { args, revisit_at } => {
                let (project, [id, reason]) = project_and_args(args)?;
                (
                    Method::POST,
                    project,
                    format!("items/{}/park", segment(&id)?),
                    Some(json!({ "reason": reason, "revisitAt": revisit_at })),
                )
            }
            Self::ItemDrop {
                args,
                reason,
                disposition,
            } => {
                let (project, [id]) = project_and_args(args)?;
                (
                    Method::POST,
                    project,
                    format!("items/{}/drop", segment(&id)?),
                    Some(json!({ "reason": reason, "disposition": disposition })),
                )
            }
            Self::ItemReopen {
                args,
                note,
                version,
            } => {
                let (project, [id]) = project_and_args(args)?;
                (
                    Method::POST,
                    project,
                    format!("items/{}/reopen", segment(&id)?),
                    Some(json!({ "note": note, "version": version })),
                )
            }
            Self::ItemPromote {
                args,
                complexity,
                repository,
                sequence,
            } => {
                let (project, [id]) = project_and_args(args)?;
                let mut body = json!({ "complexity": complexity, "repository": repository });
                if sequence {
                    body["sequence"] = serde_json::from_str(&stdin_text()?)?;
                }
                (
                    Method::POST,
                    project,
                    format!("items/{}/promote", segment(&id)?),
                    Some(body),
                )
            }
            Self::TaskAdd(args) => args.into_request()?,
        };
        Ok((method, planning_path(project.as_deref(), &path)?, body))
    }
}

impl DecisionAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        let (method, project, path, body) = match self {
            Self::List { project, pending } => (
                Method::GET,
                project,
                format!("decisions?pending={pending}"),
                None,
            ),
            Self::Add { args, options } => {
                let (project, [question]) = project_and_args(args)?;
                let input = DecisionInput { question, options };
                input.validate()?;
                (
                    Method::POST,
                    project,
                    "decisions".into(),
                    Some(serde_json::to_value(input)?),
                )
            }
            Self::Answer {
                project,
                id,
                option_id,
                answer,
                note,
                relayed,
                reason,
            } => {
                let id = segment(&id)?;
                let option_id = option_id.unwrap_or_default();
                if let Some(reason) = reason {
                    return Ok((
                        Method::POST,
                        format!("/v1/planner/decisions/{id}/answer"),
                        Some(json!({"project": project, "reason": reason, "answer": {
                            "optionId": option_id, "answer": answer,
                        }})),
                    ));
                }
                (
                    Method::POST,
                    Some(project),
                    format!("decisions/{id}/answer"),
                    Some(
                        json!({"optionId": option_id, "answer": answer, "note": note, "relayed": relayed}),
                    ),
                )
            }
        };
        Ok((method, planning_path(project.as_deref(), &path)?, body))
    }
}

pub(super) fn read_author_declaration(path: PathBuf) -> Result<AuthorDeclaration> {
    let bytes = read_with_limit(std::fs::File::open(path)?, u64::try_from(MAX_TEXT_BYTES)?)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn project_and_args<const N: usize>(
    mut args: Vec<String>,
) -> Result<(Option<String>, [String; N])> {
    // The previous form has exactly one extra argument, always at the front.
    let project = (args.len() == N + 1).then(|| args.remove(0));
    let args = args
        .try_into()
        .map_err(|_| "invalid number of planning arguments")?;
    Ok((project, args))
}

pub(super) fn planning_path(project: Option<&str>, path: &str) -> Result<String> {
    let Some(project) = project else {
        return Ok(format!("/v1/planning-current/{path}"));
    };
    if valid_key(project) {
        return Ok(format!("/v1/planning/{project}/{path}"));
    }
    let mut url = Url::parse(&format!("http://localhost/v1/planning-current/{path}"))?;
    url.query_pairs_mut().append_pair("project", project);
    let query = url.query().ok_or("missing project selector")?;
    Ok(format!("{}?{query}", url.path()))
}

pub(super) fn milestone_path(project: Option<&str>, path: &str) -> Result<String> {
    let Some(project) = project else {
        return Ok(format!("/v1/planning-current/{path}"));
    };
    if valid_key(project) {
        return Ok(format!("/v1/projects/{project}/{path}"));
    }
    let mut url = Url::parse(&format!("http://localhost/v1/planning-current/{path}"))?;
    url.query_pairs_mut().append_pair("project", project);
    let query = url.query().ok_or("missing project selector")?;
    Ok(format!("{}?{query}", url.path()))
}

fn sequence_step_request(
    args: Vec<String>,
    reason: &str,
    operation: &str,
) -> Result<(Method, Option<String>, String, Option<Value>)> {
    let (project, key, revision, target) = if operation == "append" {
        let (project, [key, revision]) = project_and_args(args)?;
        (project, key, revision, None)
    } else {
        let (project, [key, revision, target]) = project_and_args(args)?;
        (project, key, revision, Some(target))
    };
    let mut body =
        json!({"revision": revision.parse::<u64>()?, "operation": operation, "reason": reason});
    if operation != "remove" {
        body["step"] = serde_json::from_str(&stdin_text()?)?;
    }
    if let Some(target) = target {
        body[if operation == "insert" {
            "beforeStepId"
        } else {
            "stepId"
        }] = json!(target);
    }
    Ok((
        Method::POST,
        project,
        format!("lanes/{}/sequence/steps", segment(&key)?),
        Some(body),
    ))
}

fn milestone_add_request(
    project: Option<&str>,
    request_id: Option<String>,
    source: impl io::Read,
) -> Result<(Method, String, Option<Value>)> {
    let mut payload: Map<String, Value> = serde_json::from_str(&stdin_text_from(source)?)
        .map_err(|_| "milestone input must be a JSON object")?;
    merge_milestone_request_id(&mut payload, request_id)?;
    if payload
        .get("requestId")
        .and_then(Value::as_str)
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err("milestone.add requires --request-id (or requestId in stdin JSON)".into());
    }
    Ok((
        Method::POST,
        milestone_path(project, "milestones")?,
        Some(Value::Object(payload)),
    ))
}

fn merge_milestone_request_id(
    payload: &mut Map<String, Value>,
    request_id: Option<String>,
) -> Result<()> {
    let Some(flag_id) = request_id else {
        return Ok(());
    };
    match payload.get("requestId").and_then(Value::as_str) {
        Some(existing) if existing != flag_id => {
            Err("stdin requestId does not match --request-id".into())
        }
        Some(_) => Ok(()),
        None => {
            payload.insert("requestId".into(), Value::String(flag_id));
            Ok(())
        }
    }
}

fn with_optional_request_id(mut body: Value, request_id: Option<String>) -> Value {
    if let (Some(map), Some(request_id)) = (body.as_object_mut(), request_id) {
        map.insert("requestId".into(), Value::String(request_id));
    }
    body
}

fn stdin_text() -> Result<String> {
    stdin_text_from(io::stdin().lock())
}

fn stdin_text_from(source: impl io::Read) -> Result<String> {
    let limit = u64::try_from(MAX_TEXT_BYTES)?;
    Ok(String::from_utf8(read_with_limit(source, limit)?)?)
}

/// A planner's settings change, with the fields to replace read from `source`.
fn settings_request(
    domain: &str,
    revision: &str,
    reason: &str,
    source: impl io::Read,
) -> Result<(Method, String, Option<Value>)> {
    let change: Map<String, Value> = serde_json::from_str(&stdin_text_from(source)?)
        .map_err(|_| format!("{domain}.set reads a JSON object of settings fields from stdin"))?;
    Ok((
        Method::POST,
        format!("/v1/planner/settings/{domain}"),
        Some(json!({"revision": revision, "reason": reason, "change": change})),
    ))
}

fn pause_request(
    action: &str,
    group: &str,
    until_ms: u64,
    reason: &str,
) -> (Method, String, Option<Value>) {
    (
        Method::POST,
        "/v1/planner/settings/profiles/pauses".into(),
        Some(json!({"action": action, "group": group, "untilMs": until_ms, "reason": reason})),
    )
}

fn project_update_request(
    project: &str,
    revision: &str,
    reason: &str,
    source: impl io::Read,
) -> Result<(Method, String, Option<Value>)> {
    let value: nucleus_store::ProjectSettings = serde_json::from_str(&stdin_text_from(source)?)
        .map_err(|_| "project.update reads one JSON project registration from stdin")?;
    Ok(project_edit_request(
        revision,
        reason,
        &json!({
            "action": "update", "project": project, "value": value,
        }),
    ))
}

fn project_edit_request(
    revision: &str,
    reason: &str,
    change: &Value,
) -> (Method, String, Option<Value>) {
    (
        Method::POST,
        "/v1/planner/settings/projects".into(),
        Some(json!({"revision": revision, "reason": reason, "change": change})),
    )
}

/// The tell request that answers a delivered message's reply handle.
fn reply_request(handle: &str, text: &str) -> (Method, String, Option<Value>) {
    (
        Method::POST,
        "/v1/planning/tell".into(),
        Some(json!({"to": {"reply": handle}, "text": text})),
    )
}

/// Message text is typed on the command line, or read from stdin when it is `-`.
pub(super) fn message_text(text: String, stdin: impl io::Read) -> Result<String> {
    if text == "-" {
        stdin_text_from(stdin)
    } else {
        Ok(text)
    }
}

fn merge_hold_amend_request(
    id: &str,
    version: i64,
    hold_id: &str,
    reason: &str,
    brief: String,
    brief_version: Option<u64>,
) -> Result<(Method, String, Option<Value>)> {
    let mut body = Map::new();
    body.insert("version".into(), Value::from(version));
    body.insert("holdId".into(), Value::from(hold_id));
    body.insert("reason".into(), Value::from(reason));
    body.insert("brief".into(), Value::from(brief));
    if let Some(bv) = brief_version {
        body.insert("briefVersion".into(), Value::from(bv));
    }
    Ok((
        Method::POST,
        format!(
            "/v1/planner/tasks/{}/merge-hold/amend",
            super::task_segment(id)?
        ),
        Some(Value::Object(body)),
    ))
}

fn removal_path(project: &str) -> Result<String> {
    Ok(format!(
        "/v1/planner/settings/projects/{}/removal",
        project_segment(project)?
    ))
}

fn project_segment(value: &str) -> Result<&str> {
    Projects::valid_id(value)
        .then_some(value)
        .ok_or_else(|| "invalid project ID".into())
}

pub(super) fn segment(value: &str) -> Result<&str> {
    valid_key(value)
        .then_some(value)
        .ok_or_else(|| "invalid planning key or record ID".into())
}

fn parse_complexity(value: &str) -> std::result::Result<Complexity, String> {
    serde_json::from_value(Value::String(value.into()))
        .map_err(|_| "use very_low, low, medium, high or very_high".into())
}

fn decision_option(value: &str) -> std::result::Result<DecisionOption, String> {
    let (id, label) = value.split_once('=').ok_or("expected id=label")?;
    if !valid_key(id) || label.trim().is_empty() {
        return Err("an option needs a valid ID and a label".into());
    }
    Ok(DecisionOption {
        id: id.into(),
        label: label.into(),
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use reqwest::Method;
    use serde_json::json;

    use super::{
        Action as Planning, ItemAction, MilestoneEditAction, PlannerMessageAction, ProfileAction,
        ProjectAction, SettingsAction,
    };
    use crate::{Action, Cli};

    #[test]
    fn decision_add_requires_distinct_labels_after_trimming() {
        let parse = |last: &str| {
            let parsed = Cli::try_parse_from([
                "nucleus",
                "decision.add",
                "Choose a route",
                "--option",
                "one=Same",
                "--option",
                "two=Other",
                "--option",
                "three=Third",
                "--option",
                last,
            ])
            .expect("valid CLI arguments");
            let Action::Planning(action) = parsed.action else {
                panic!("planning command")
            };
            action.request()
        };
        assert_eq!(
            parse("four= Same ").unwrap_err().to_string(),
            "decision option labels must be distinct"
        );
        assert_eq!(
            parse("four=Fourth").unwrap().2.unwrap()["options"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn decision_answer_sends_the_option_and_verbatim_relay_quote() {
        let quote = "  Go ahead.\nThat’s the one. ";
        for (args, option, answer) in [
            (vec!["approve"], "approve", None),
            (vec!["--answer", "Go ahead."], "", Some("Go ahead.")),
        ] {
            let parsed = Cli::try_parse_from(
                ["nucleus", "decision.answer", "project", "d-test"]
                    .into_iter()
                    .chain(args)
                    .chain(["--relayed", quote]),
            )
            .unwrap();
            let Action::Planning(action) = parsed.action else {
                panic!("expected a planning command");
            };
            let (_, path, body) = action.request().unwrap();
            assert_eq!(path, "/v1/planning/project/decisions/d-test/answer");
            assert_eq!(
                body.unwrap(),
                serde_json::json!({
                    "optionId": option, "answer": answer, "note": null, "relayed": quote
                })
            );
        }
    }

    #[test]
    fn instructed_answer_uses_the_planner_route() {
        let base = ["nucleus", "decision.answer", "Fixture Project", "d-test"];
        for (args, option, answer) in [
            (vec!["approve"], "approve", None),
            (vec!["--answer", "After checks"], "", Some("After checks")),
        ] {
            let argv = base
                .into_iter()
                .chain(args)
                .chain(["--reason", "As requested"]);
            let Action::Planning(action) = Cli::try_parse_from(argv).unwrap().action else {
                panic!("expected a planning command");
            };
            let (method, path, body) = action.request().unwrap();
            assert_eq!(method, reqwest::Method::POST);
            assert_eq!(path, "/v1/planner/decisions/d-test/answer");
            assert_eq!(
                body.unwrap(),
                serde_json::json!({
                    "project": "Fixture Project", "reason": "As requested",
                    "answer": {"optionId": option, "answer": answer},
                })
            );
        }
        for invalid in [
            vec!["--answer", "After checks"],
            vec![
                "approve",
                "--reason",
                "As requested",
                "--relayed",
                "Go ahead",
            ],
        ] {
            assert!(Cli::try_parse_from(base.into_iter().chain(invalid)).is_err());
        }
    }

    #[test]
    fn project_archive_and_restore_send_the_selector_and_reason() {
        for verb in ["archive", "restore"] {
            let command = format!("project.{verb}");
            for (project, path) in [
                ("repo-abc", format!("/v1/planning/repo-abc/{verb}")),
                (
                    "Old Product",
                    format!("/v1/planning-current/{verb}?project=Old+Product"),
                ),
            ] {
                let parsed = Cli::try_parse_from([
                    "nucleus",
                    command.as_str(),
                    project,
                    "--reason",
                    "Asked in chat",
                ])
                .expect("project command");
                let Action::Planning(action) = parsed.action else {
                    panic!("expected a planning command");
                };
                let (method, requested, body) = action.request().expect("project request");
                assert_eq!(method, reqwest::Method::POST);
                assert_eq!(requested, path);
                assert_eq!(
                    body.unwrap(),
                    serde_json::json!({"reason": "Asked in chat"})
                );
            }
            assert!(Cli::try_parse_from(["nucleus", command.as_str(), "repo-abc"]).is_err());
            assert!(
                Cli::try_parse_from(["nucleus", command.as_str(), "--reason", "Missing project"])
                    .is_err()
            );
        }
    }

    #[test]
    fn retired_commands_are_not_accepted() {
        assert!(Cli::try_parse_from(["nucleus", "admit", "id", "ref"]).is_err());
        assert!(Cli::try_parse_from(["nucleus", "settings"]).is_err());
        assert!(
            Cli::try_parse_from([
                "nucleus",
                "task.add",
                "project",
                "--id",
                "id",
                "--reference",
                "ref",
                "--repository",
                "example/repo"
            ])
            .is_ok()
        );
    }

    #[test]
    fn dispatch_commands_read_the_revision_and_send_the_change() {
        let request = |args: &[&str]| {
            let parsed =
                Cli::try_parse_from(std::iter::once("nucleus").chain(args.iter().copied()))
                    .expect("dispatch command");
            let Action::Planning(action) = parsed.action else {
                panic!("expected a planning command");
            };
            action
        };
        for (args, path) in [
            (["dispatch.get"], "/v1/settings/dispatch"),
            (["hosts.get"], "/v1/settings/hosts"),
            (["storage.get"], "/v1/settings/storage"),
            (["planner.actions"], "/v1/planner/actions"),
            (["checkout.cleanup"], "/v1/planner/checkout-cleanup"),
        ] {
            let (method, requested, body) = request(&args).request().expect("read request");
            assert_eq!(method, reqwest::Method::GET);
            assert_eq!(requested, path);
            assert_eq!(body, None);
        }
        let parsed = request(&["dispatch.set", "revision-1", "--reason", "Asked in chat"]);
        let Planning::Settings(SettingsAction::DispatchSet { revision, reason }) = parsed else {
            panic!("expected dispatch.set");
        };
        let send =
            |input: &str| super::settings_request("dispatch", &revision, &reason, input.as_bytes());
        let (method, path, body) = send(r#"{"mode":"stopped","usageUntilMs":null}"#).unwrap();
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/planner/settings/dispatch");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({
                "revision": "revision-1", "reason": "Asked in chat",
                "change": {"mode": "stopped", "usageUntilMs": null},
            })
        );
        for input in ["", "stopped", "[]"] {
            assert!(send(input).is_err(), "{input}");
        }
        for verb in ["dispatch.set", "hosts.set", "storage.set"] {
            assert!(Cli::try_parse_from(["nucleus", verb, "revision-1"]).is_err());
            assert!(Cli::try_parse_from(["nucleus", verb, "--reason", "No revision"]).is_err());
        }
        let parsed = request(&["hosts.set", "rev-h", "--reason", "Move T3 port"]);
        let Planning::Settings(SettingsAction::HostsSet { revision, reason }) = parsed else {
            panic!("expected hosts.set");
        };
        let (method, path, body) = super::settings_request(
            "hosts",
            &revision,
            &reason,
            br#"{"t3":{"endpoint":"http://127.0.0.1:4100","credentialRef":"T3_SYNTHETIC_KEY"}}"#
                .as_slice(),
        )
        .unwrap();
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/planner/settings/hosts");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({
                "revision": "rev-h",
                "reason": "Move T3 port",
                "change": {"t3": {"endpoint": "http://127.0.0.1:4100", "credentialRef": "T3_SYNTHETIC_KEY"}},
            })
        );
        let parsed = request(&["storage.set", "rev-s", "--reason", "Tune retention"]);
        let Planning::Settings(SettingsAction::StorageSet { revision, reason }) = parsed else {
            panic!("expected storage.set");
        };
        let (method, path, body) = super::settings_request(
            "storage",
            &revision,
            &reason,
            br#"{"retention":{"keepNewest":5,"maxAgeDays":30}}"#.as_slice(),
        )
        .unwrap();
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/planner/settings/storage");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({
                "revision": "rev-s",
                "reason": "Tune retention",
                "change": {"retention": {"keepNewest": 5, "maxAgeDays": 30}},
            })
        );
    }

    #[test]
    fn board_revocation_cli_sends_the_revision_and_reason() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("nucleus").chain(args.iter().copied()))
        };
        for (args, method, expected_body) in [
            (&["board.revoke-preview"][..], reqwest::Method::GET, None),
            (
                &["board.revoke", "rev-1", "--reason", "Operator asked"],
                reqwest::Method::POST,
                Some(serde_json::json!({"revision": "rev-1", "reason": "Operator asked"})),
            ),
        ] {
            let Action::Planning(action) = parse(args).unwrap().action else {
                panic!("expected a planning command");
            };
            assert_eq!(
                action.request().unwrap(),
                (method, "/v1/planner/board/revoke".into(), expected_body)
            );
        }
        assert!(parse(&["board.revoke", "rev-1"]).is_err());
        assert!(parse(&["board.revoke", "--reason", "Operator asked"]).is_err());
    }

    #[test]
    fn profile_cli_reads_and_writes_the_controller_routes() {
        let action = |args: &[&str]| {
            let parsed =
                Cli::try_parse_from(std::iter::once("nucleus").chain(args.iter().copied()))
                    .expect("profile command");
            let Action::Planning(action) = parsed.action else {
                panic!("expected a planning command");
            };
            action
        };
        for (command, path) in [
            ("profiles.get", "/v1/settings/profiles"),
            ("profiles.pauses", "/v1/settings/profiles/pauses"),
        ] {
            assert_eq!(
                action(&[command]).request().unwrap(),
                (Method::GET, path.into(), None)
            );
        }
        let Planning::Profile(ProfileAction::ProfilesSet { revision, reason }) =
            action(&["profiles.set", "revision-1", "--reason", "Asked in chat"])
        else {
            panic!("expected profiles.set");
        };
        let input = br#"{"pausedGroups":["team / monthly"]}"#;
        assert_eq!(
            super::settings_request("profiles", &revision, &reason, input.as_slice()).unwrap(),
            (
                Method::POST,
                "/v1/planner/settings/profiles".into(),
                Some(
                    json!({"revision":"revision-1","reason":"Asked in chat","change":{"pausedGroups":["team / monthly"]}})
                )
            )
        );
        for (command, kind) in [
            ("profiles.pause", "record"),
            ("profiles.clear-pause", "clear_fallback"),
        ] {
            let request = action(&[
                command,
                "team / monthly",
                "60000",
                "--reason",
                "Asked in chat",
            ])
            .request()
            .unwrap();
            assert_eq!(
                request,
                (
                    Method::POST,
                    "/v1/planner/settings/profiles/pauses".into(),
                    Some(
                        json!({"action":kind,"group":"team / monthly","untilMs":60000,"reason":"Asked in chat"})
                    )
                )
            );
            assert!(Cli::try_parse_from(["nucleus", command, "team / monthly", "60000"]).is_err());
        }
        assert!(Cli::try_parse_from(["nucleus", "profiles.set", "revision-1"]).is_err());
    }

    #[test]
    fn project_removal_commands_use_the_delegated_endpoint() {
        let parse = |args: &[&str]| {
            let parsed =
                Cli::try_parse_from(std::iter::once("nucleus").chain(args.iter().copied()))
                    .expect("project removal command");
            let Action::Planning(action) = parsed.action else {
                panic!("expected a planning command");
            };
            action
        };
        assert_eq!(
            parse(&["project.remove-preview", "project-a"])
                .request()
                .unwrap(),
            (
                Method::GET,
                "/v1/planner/settings/projects/project-a/removal".into(),
                None,
            )
        );
        assert_eq!(
            parse(&[
                "project.remove",
                "project-a",
                "digest-1",
                "--reason",
                "Operator asked",
            ])
            .request()
            .unwrap(),
            (
                Method::POST,
                "/v1/planner/settings/projects/project-a/removal".into(),
                Some(json!({"digest": "digest-1", "reason": "Operator asked"})),
            )
        );
        assert!(
            Cli::try_parse_from(["nucleus", "project.remove", "project-a", "digest-1"]).is_err()
        );
        assert!(
            Cli::try_parse_from([
                "nucleus",
                "project.remove",
                "project-a",
                "--reason",
                "Operator asked",
            ])
            .is_err()
        );
        for len in [128, 129, 240] {
            let project = "p".repeat(len);
            let expected_path = format!("/v1/planner/settings/projects/{project}/removal");
            assert_eq!(
                parse(&["project.remove-preview", &project])
                    .request()
                    .unwrap(),
                (Method::GET, expected_path.clone(), None)
            );
            assert_eq!(
                parse(&[
                    "project.remove",
                    &project,
                    "digest-1",
                    "--reason",
                    "Operator asked",
                ])
                .request()
                .unwrap(),
                (
                    Method::POST,
                    expected_path,
                    Some(json!({"digest": "digest-1", "reason": "Operator asked"})),
                )
            );
        }
        let overlong = "p".repeat(241);
        for invalid in ["../escape", "a/b", ".", "..", &overlong] {
            assert!(
                parse(&["project.remove-preview", invalid])
                    .request()
                    .is_err()
            );
            assert!(
                parse(&[
                    "project.remove",
                    invalid,
                    "digest-1",
                    "--reason",
                    "Operator asked",
                ])
                .request()
                .is_err()
            );
        }
    }

    #[test]
    fn project_edit_commands_use_the_delegated_endpoint() {
        let parse = |args: &[&str]| {
            let parsed =
                Cli::try_parse_from(std::iter::once("nucleus").chain(args.iter().copied()))
                    .expect("project command");
            let Action::Planning(action) = parsed.action else {
                panic!("expected a planning command");
            };
            action
        };
        let (method, path, body) = parse(&["projects.get"]).request().unwrap();
        assert_eq!(method, reqwest::Method::GET);
        assert_eq!(path, "/v1/settings/projects");
        assert!(body.is_none());

        let check = |(method, path, body), change| {
            assert_eq!(method, reqwest::Method::POST);
            assert_eq!(path, "/v1/planner/settings/projects");
            assert_eq!(
                body,
                Some(
                    serde_json::json!({"revision":"revision-1","reason":"Asked in chat","change":change})
                )
            );
        };
        let mut cases = [
            (
                vec![
                    "project.reassign",
                    "example/repo",
                    "project-a",
                    "revision-1",
                ],
                serde_json::json!({"action":"reassign","origin":"example/repo","toProject":"project-a"}),
            ),
            (
                vec!["project.clear-planner", "project-a", "revision-1"],
                serde_json::json!({"action":"clear-planner","project":"project-a"}),
            ),
        ];
        for (args, change) in &mut cases {
            assert!(
                Cli::try_parse_from(std::iter::once("nucleus").chain(args.iter().copied()))
                    .is_err()
            );
            args.extend(["--reason", "Asked in chat"]);
            check(parse(args).request().unwrap(), change.clone());
        }
        assert!(
            Cli::try_parse_from(["nucleus", "project.update", "project-a", "revision-1"]).is_err()
        );
        let Planning::Project(ProjectAction::ProjectUpdate {
            project,
            revision,
            reason,
        }) = parse(&[
            "project.update",
            "project-a",
            "revision-1",
            "--reason",
            "Asked in chat",
        ])
        else {
            panic!("expected project.update");
        };
        let value = serde_json::json!({"name":"Renamed","archived":false,"repositories":[]});
        check(
            super::project_update_request(
                &project,
                &revision,
                &reason,
                value.to_string().as_bytes(),
            )
            .unwrap(),
            serde_json::json!({"action":"update","project":"project-a","value":value}),
        );
        assert!(
            super::project_update_request(
                &project,
                &revision,
                &reason,
                br#"{"projects":{}}"#.as_slice()
            )
            .is_err()
        );
    }

    #[test]
    fn project_tell_cli_uses_the_planner_endpoint() {
        let parsed = Cli::try_parse_from([
            "nucleus",
            "tell",
            "One",
            "An update",
            "--project",
            "Two",
            "--project",
            "Three",
        ])
        .expect("tell command");
        let Action::Planning(action) = parsed.action else {
            panic!("expected a planning command");
        };
        assert!(!action.uses_ticket());
        let (method, path, body) = action.request().expect("tell request");
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/planning/tell");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({"to": ["One", "Two", "Three"], "text": "An update"})
        );
    }

    #[test]
    fn project_tell_reads_its_text_from_stdin_when_it_is_a_dash() {
        let parsed = Cli::try_parse_from(["nucleus", "tell", "One", "-"]).expect("tell command");
        let Action::Planning(Planning::PlannerMessage(action)) = parsed.action else {
            panic!("expected tell");
        };
        let (method, path, body) = action
            .request_with_stdin(std::io::Cursor::new("Update from stdin"))
            .expect("tell request");
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/planning/tell");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({"to":"One", "text":"Update from stdin"})
        );
    }

    #[test]
    fn project_tell_cli_accepts_the_delivered_reply_command() {
        let parsed = Cli::try_parse_from([
            "nucleus",
            "tell",
            r#"{"to":{"reply":"nreply_example"}}"#,
            "Answer",
        ])
        .unwrap();
        let Action::Planning(action) = parsed.action else {
            panic!("expected tell");
        };
        let (_, path, body) = action.request().unwrap();
        assert_eq!(path, "/v1/planning/tell");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({"to":{"reply":"nreply_example"}, "text":"Answer"})
        );
    }

    /// Request cases shared with the service tests, so both sides name the same bodies.
    fn shared_reply_fixtures() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../nucleus-service/tests/fixtures/tell-replies.json"
        ))
        .expect("shared reply fixtures")
    }

    fn fixture_argv(case: &serde_json::Value) -> Vec<&str> {
        case["argv"]
            .as_array()
            .expect("argv")
            .iter()
            .map(|arg| arg.as_str().expect("argv string"))
            .collect()
    }

    #[test]
    fn reply_and_legacy_tell_commands_build_the_shared_fixture_bodies() {
        let fixtures = shared_reply_fixtures();
        for name in [
            "shortReply",
            "legacyReply",
            "legacyJsonTell",
            "expiredReply",
        ] {
            let case = &fixtures[name];
            let parsed = Cli::try_parse_from(std::iter::once("nucleus").chain(fixture_argv(case)))
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let Action::Planning(action) = parsed.action else {
                panic!("{name}: expected a planning command");
            };
            assert!(!action.uses_ticket(), "{name}");
            let (method, path, body) = action.request().unwrap();
            assert_eq!(method, reqwest::Method::POST, "{name}");
            assert_eq!(path, "/v1/planning/tell", "{name}");
            assert_eq!(body.unwrap(), case["body"], "{name}");
        }
    }

    #[test]
    fn reply_reads_its_text_from_stdin_in_the_shared_fixture() {
        let case = &shared_reply_fixtures()["stdinReply"];
        let parsed = Cli::try_parse_from(std::iter::once("nucleus").chain(fixture_argv(case)))
            .expect("stdin reply");
        let Action::Planning(Planning::PlannerMessage(PlannerMessageAction::Reply {
            handle,
            text,
        })) = parsed.action
        else {
            panic!("expected a reply");
        };
        assert_eq!(text, "-");
        let (_, _, body) = PlannerMessageAction::Reply { handle, text }
            .request_with_stdin(std::io::Cursor::new(
                case["stdin"].as_str().expect("stdin text"),
            ))
            .unwrap();
        assert_eq!(body.unwrap(), case["body"]);
    }

    #[test]
    fn message_text_reads_stdin_only_for_a_dash() {
        assert_eq!(
            super::message_text("-".into(), std::io::Cursor::new("From stdin")).unwrap(),
            "From stdin"
        );
        assert_eq!(
            super::message_text("Typed".into(), std::io::Cursor::new("ignored")).unwrap(),
            "Typed"
        );
    }

    #[test]
    fn reply_cli_needs_a_handle_and_text() {
        assert!(Cli::try_parse_from(["nucleus", "reply", "r6e39f1a"]).is_err());
        assert!(Cli::try_parse_from(["nucleus", "reply"]).is_err());
    }

    #[test]
    fn planning_cli_routes_implicit_and_explicit_projects() {
        for (args, expected) in [
            (&["plan.get"][..], "/v1/planning-current/plan"),
            (&["item.list", "product"], "/v1/planning/product/items"),
            (
                &["decision.list", "--pending", "Exact T3 Alpha"],
                "/v1/planning-current/decisions?pending=true&project=Exact+T3+Alpha",
            ),
            (
                &["item.park", "item-id", "--revisit-at", "2026-12-01", "Wait"],
                "/v1/planning-current/items/item-id/park",
            ),
            (
                &["item.park", "product", "item-id", "Wait"],
                "/v1/planning/product/items/item-id/park",
            ),
            (
                &["item.reopen", "item-id", "--note", "Again"],
                "/v1/planning-current/items/item-id/reopen",
            ),
            (
                &["item.reopen", "product", "item-id"],
                "/v1/planning/product/items/item-id/reopen",
            ),
            (
                &["item.promote", "item-id"],
                "/v1/planning-current/items/item-id/promote",
            ),
        ] {
            let parsed = Cli::try_parse_from(["nucleus"].into_iter().chain(args.iter().copied()))
                .expect("planning command");
            let Action::Planning(action) = parsed.action else {
                panic!("expected a planning command");
            };
            let (_, path, _) = action.request().expect("planning request");
            assert_eq!(path, expected);
        }
    }

    #[test]
    fn item_promote_sends_the_selected_repository_and_complexity() {
        let parsed = Cli::try_parse_from([
            "nucleus",
            "item.promote",
            "product",
            "item-id",
            "--repository",
            "example/second",
            "--complexity",
            "low",
        ])
        .unwrap();
        let Action::Planning(action) = parsed.action else {
            panic!("expected a planning command");
        };
        let (method, path, body) = action.request().unwrap();
        assert_eq!(method, Method::POST);
        assert_eq!(path, "/v1/planning/product/items/item-id/promote");
        assert_eq!(
            body,
            Some(json!({"repository": "example/second", "complexity": "low"}))
        );
    }

    #[test]
    fn planning_item_add_distinguishes_project_from_kind_by_arity() {
        for (positionals, expected) in [
            (&["papercut", "Fix it"][..], None),
            (&["lead", "papercut", "Fix it"], Some("lead")),
        ] {
            let parsed = Cli::try_parse_from(
                ["nucleus", "item.add"]
                    .into_iter()
                    .chain(positionals.iter().copied())
                    .chain(["--lane", "interface"]),
            )
            .expect("item.add");
            let Action::Planning(Planning::Item(ItemAction::ItemAdd { args, lanes })) =
                parsed.action
            else {
                panic!("expected item.add");
            };
            let (project, [kind, title]) = super::project_and_args(args).expect("item arguments");
            assert_eq!(project.as_deref(), expected);
            assert_eq!(kind, "papercut");
            assert_eq!(title, "Fix it");
            assert_eq!(lanes, ["interface"]);
        }
    }

    #[test]
    fn report_only_lane_put_uses_a_ticket_without_controller_metadata() {
        let input = ["nucleus", "lane.put", "project", "qa", "1"];
        let worker = Cli::try_parse_from(input.into_iter().chain(["--ticket", "/scratch/ticket"]))
            .expect("run-ticket edit");
        assert!(matches!(worker.action, Action::Planning(action) if action.uses_ticket()));
        let controller = Cli::try_parse_from(input.into_iter().chain(["QA", "Qualification"]))
            .expect("controller edit");
        assert!(matches!(controller.action, Action::Planning(action) if !action.uses_ticket()));
    }

    fn assert_cli_routes(
        cases: Vec<(
            &'static [&'static str],
            Method,
            &'static str,
            Option<serde_json::Value>,
        )>,
    ) {
        for (argv, expected_method, expected_path, expected_body) in cases {
            let parsed = Cli::try_parse_from(argv).expect("milestone command");
            let Action::Planning(action) = parsed.action else {
                panic!("expected planning action");
            };
            let (method, path, body) = action.request().expect("milestone request");
            assert_eq!(method, expected_method);
            assert_eq!(path, expected_path);
            assert_eq!(body, expected_body);
        }
    }

    #[test]
    fn milestone_commands_target_project_milestone_routes() {
        assert_cli_routes(vec![
            (
                &["nucleus", "milestone.list", "product"][..],
                Method::GET,
                "/v1/projects/product/milestones",
                None,
            ),
            (
                &["nucleus", "milestone.list"][..],
                Method::GET,
                "/v1/planning-current/milestones",
                None,
            ),
            (
                &["nucleus", "milestone.get", "product", "ms-1"][..],
                Method::GET,
                "/v1/projects/product/milestones/ms-1",
                None,
            ),
            (
                &[
                    "nucleus",
                    "milestone.lane.add",
                    "product",
                    "ms-1",
                    "2",
                    "delivery",
                ][..],
                Method::POST,
                "/v1/projects/product/milestones/ms-1/lanes",
                Some(json!({"revision": 2, "lane": "delivery"})),
            ),
            (
                &[
                    "nucleus",
                    "milestone.lane.remove",
                    "product",
                    "ms-1",
                    "3",
                    "delivery",
                    "--reason",
                    "Deferred",
                ][..],
                Method::DELETE,
                "/v1/projects/product/milestones/ms-1/lanes/delivery",
                Some(json!({"revision": 3, "reason": "Deferred"})),
            ),
            (
                &[
                    "nucleus",
                    "milestone.reopen",
                    "product",
                    "ms-1",
                    "4",
                    "--reason",
                    "Revise scope",
                ][..],
                Method::POST,
                "/v1/projects/product/milestones/ms-1/reopen",
                Some(json!({"revision": 4, "reason": "Revise scope"})),
            ),
            (
                &[
                    "nucleus",
                    "milestone.activate",
                    "product",
                    "ms-1",
                    "5",
                    "--request-id",
                    "req-act-5",
                ][..],
                Method::POST,
                "/v1/projects/product/milestones/ms-1/activate",
                Some(json!({"revision": 5, "requestId": "req-act-5"})),
            ),
            (
                &[
                    "nucleus",
                    "milestone.cancel",
                    "product",
                    "ms-1",
                    "6",
                    "--reason",
                    "Superseded",
                ][..],
                Method::POST,
                "/v1/projects/product/milestones/ms-1/cancel",
                Some(json!({"revision": 6, "reason": "Superseded"})),
            ),
        ]);
    }

    #[test]
    fn milestone_cut2_commands_target_wakeup_and_close_routes() {
        assert_cli_routes(vec![
            (
                &[
                    "nucleus",
                    "milestone.close",
                    "product",
                    "ms-1",
                    "7",
                    "--outcome",
                    "checked",
                    "--reason",
                    "Approved in planner thread",
                    "--relayed",
                    "Proceed",
                    "--request-id",
                    "req-close-7",
                ][..],
                Method::POST,
                "/v1/projects/product/milestones/ms-1/close",
                Some(json!({
                    "revision": 7,
                    "outcome": "checked",
                    "reason": "Approved in planner thread",
                    "relayed": "Proceed",
                    "requestId": "req-close-7",
                })),
            ),
            (
                &["nucleus", "milestone.wakeups", "product"][..],
                Method::GET,
                "/v1/projects/product/milestones/wakeups",
                None,
            ),
            (
                &["nucleus", "milestone.wakeups"][..],
                Method::GET,
                "/v1/planning-current/milestones/wakeups",
                None,
            ),
            (
                &["nucleus", "milestone.wakeup.acknowledge", "product", "mw-1"][..],
                Method::POST,
                "/v1/projects/product/milestones/wakeups/mw-1/acknowledge",
                None,
            ),
        ]);
    }

    #[test]
    fn milestone_add_requires_request_id_unless_supplied_on_stdin() {
        let missing = Cli::try_parse_from(["nucleus", "milestone.add", "product"]).unwrap();
        let Action::Planning(super::Action::MilestoneEdit(MilestoneEditAction::Add {
            project,
            request_id,
        })) = missing.action
        else {
            panic!("expected milestone.add action");
        };
        let err = super::milestone_add_request(
            project.as_deref(),
            request_id,
            r#"{"title":"No Key","targetKind":"checkpoint"}"#.as_bytes(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("requestId"));

        let with_flag = Cli::try_parse_from([
            "nucleus",
            "milestone.add",
            "product",
            "--request-id",
            "cli-req-1",
        ])
        .unwrap();
        let Action::Planning(super::Action::MilestoneEdit(MilestoneEditAction::Add {
            project,
            request_id,
        })) = with_flag.action
        else {
            panic!("expected milestone.add action");
        };
        let (method, path, body) = super::milestone_add_request(
            project.as_deref(),
            request_id,
            r#"{"title":"Keyed","targetKind":"checkpoint"}"#.as_bytes(),
        )
        .unwrap();
        assert_eq!(method, Method::POST);
        assert_eq!(path, "/v1/projects/product/milestones");
        assert_eq!(
            body.unwrap(),
            json!({"title":"Keyed","targetKind":"checkpoint","requestId":"cli-req-1"})
        );
    }

    #[test]
    fn checkout_disposition_requires_one_outcome_and_explains_the_files() {
        let base = [
            "nucleus",
            "checkout.dispose",
            "repo#42",
            "--obligation-id",
            "7",
            "--reason",
            "Saved the draft",
        ];
        assert!(Cli::try_parse_from(base).is_err());
        assert!(
            Cli::try_parse_from(
                base.into_iter()
                    .chain(["--removed", "--retained-at", "/saved"])
            )
            .is_err()
        );
        let parsed =
            Cli::try_parse_from(base.into_iter().chain(["--retained-at", "/saved"])).unwrap();
        let Action::Planning(action) = parsed.action else {
            panic!("expected a planning command");
        };
        let (method, path, body) = action.request().unwrap();
        assert_eq!(method, Method::POST);
        assert_eq!(path, "/v1/planner/tasks/repo%2342/checkout-cleanup");
        assert_eq!(
            body,
            Some(json!({
                "obligationId": 7,
                "reason": "Saved the draft",
                "disposition": {"outcome": "retained", "location": "/saved"},
            }))
        );
    }

    #[test]
    fn merge_hold_release_and_amend_cli_require_version_hold_id_and_reason() {
        let parsed = Cli::try_parse_from([
            "nucleus",
            "merge-hold.release",
            "repo#42",
            "--version",
            "7",
            "--hold-id",
            "mh_abc",
            "--reason",
            "Operator asked in chat",
        ])
        .expect("merge-hold.release");
        let Action::Planning(action) = parsed.action else {
            panic!("expected planning command");
        };
        let (method, path, body) = action.request().expect("release request");
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/planner/tasks/repo%2342/merge-hold/release");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({
                "version": 7,
                "holdId": "mh_abc",
                "reason": "Operator asked in chat",
            })
        );

        let (method, path, body) = super::merge_hold_amend_request(
            "repo#42",
            7,
            "mh_abc",
            "Operator approved new brief",
            "---\nqueue:\n  complexity: low\n---\nUpdated".into(),
            Some(2),
        )
        .expect("amend request");
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/planner/tasks/repo%2342/merge-hold/amend");
        assert_eq!(
            body.unwrap(),
            serde_json::json!({
                "version": 7,
                "holdId": "mh_abc",
                "reason": "Operator approved new brief",
                "brief": "---\nqueue:\n  complexity: low\n---\nUpdated",
                "briefVersion": 2,
            })
        );

        assert!(
            Cli::try_parse_from([
                "nucleus",
                "merge-hold.release",
                "repo#42",
                "--version",
                "7",
                "--hold-id",
                "mh_abc",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "nucleus",
                "merge-hold.release",
                "repo#42",
                "--version",
                "7",
                "--reason",
                "Operator asked",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "nucleus",
                "merge-hold.amend",
                "repo#42",
                "--hold-id",
                "mh_abc",
                "--reason",
                "Operator asked",
            ])
            .is_err()
        );
    }

    const PLANNING_PARSER_GUARD_CASES: &[(&str, &[&str], bool)] = &[
        ("mcp.token.create", &["mcp.token.create", "tok"], true),
        ("mcp.token.list", &["mcp.token.list"], true),
        ("mcp.token.revoke", &["mcp.token.revoke", "tok"], true),
        ("tell", &["tell", "project", "hello"], true),
        ("reply", &["reply", "r1234567", "ok"], true),
        ("planner.claim", &["planner.claim"], true),
        (
            "project.archive",
            &["project.archive", "project", "--reason", "done"],
            true,
        ),
        (
            "project.restore",
            &["project.restore", "project", "--reason", "needed"],
            true,
        ),
        ("projects.get", &["projects.get"], true),
        (
            "project.update",
            &["project.update", "project", "rev-1", "--reason", "sync"],
            false,
        ),
        (
            "project.reassign",
            &[
                "project.reassign",
                "owner/repo",
                "project",
                "rev-1",
                "--reason",
                "move",
            ],
            true,
        ),
        (
            "project.clear-planner",
            &[
                "project.clear-planner",
                "project",
                "rev-1",
                "--reason",
                "clear",
            ],
            true,
        ),
        (
            "project.remove-preview",
            &["project.remove-preview", "project"],
            true,
        ),
        (
            "project.remove",
            &[
                "project.remove",
                "project",
                "digest-1",
                "--reason",
                "remove",
            ],
            true,
        ),
        ("dispatch.get", &["dispatch.get"], true),
        (
            "dispatch.set",
            &["dispatch.set", "rev-1", "--reason", "tune"],
            false,
        ),
        ("hosts.get", &["hosts.get"], true),
        (
            "hosts.set",
            &["hosts.set", "rev-1", "--reason", "host"],
            false,
        ),
        ("storage.get", &["storage.get"], true),
        (
            "storage.set",
            &["storage.set", "rev-1", "--reason", "storage"],
            false,
        ),
        ("board.revoke-preview", &["board.revoke-preview"], true),
        (
            "board.revoke",
            &["board.revoke", "rev-1", "--reason", "revoke"],
            true,
        ),
        ("profiles.get", &["profiles.get"], true),
        (
            "profiles.set",
            &["profiles.set", "rev-1", "--reason", "profiles"],
            false,
        ),
        ("profiles.pauses", &["profiles.pauses"], true),
        (
            "profiles.pause",
            &["profiles.pause", "grp", "60000", "--reason", "limit"],
            true,
        ),
        (
            "profiles.clear-pause",
            &[
                "profiles.clear-pause",
                "grp",
                "60000",
                "--reason",
                "topped up",
            ],
            true,
        ),
        ("planner.actions", &["planner.actions"], true),
        ("checkout.cleanup", &["checkout.cleanup"], true),
        (
            "checkout.dispose",
            &[
                "checkout.dispose",
                "repo#1",
                "--obligation-id",
                "1",
                "--reason",
                "cleaned",
                "--removed",
            ],
            true,
        ),
        (
            "merge-hold.release",
            &[
                "merge-hold.release",
                "repo#1",
                "--version",
                "1",
                "--hold-id",
                "mh_1",
                "--reason",
                "ok",
            ],
            true,
        ),
        (
            "merge-hold.amend",
            &[
                "merge-hold.amend",
                "repo#1",
                "--version",
                "1",
                "--hold-id",
                "mh_1",
                "--reason",
                "amend",
            ],
            false,
        ),
        ("plan.get", &["plan.get"], true),
        ("plan.set", &["plan.set", "1"], false),
        (
            "lane.get",
            &["lane.get", "project", "delivery", "--ticket", "/tmp/t.json"],
            false,
        ),
        (
            "lane.put",
            &["lane.put", "project", "delivery", "1", "Title", "Aim"],
            false,
        ),
        (
            "lane.runway.get",
            &["lane.runway.get", "project", "delivery"],
            true,
        ),
        (
            "lane.runway.set",
            &["lane.runway.set", "project", "delivery"],
            false,
        ),
        ("lane.phase.done", &["lane.phase.done", "delivery"], true),
        ("lane.pause", &["lane.pause", "delivery"], true),
        (
            "lane.resume",
            &["lane.resume", "delivery", "--relayed", "Looks good."],
            true,
        ),
        (
            "lane.sequence.get",
            &["lane.sequence.get", "project", "delivery"],
            true,
        ),
        (
            "lane.sequence.set",
            &["lane.sequence.set", "project", "delivery", "1"],
            false,
        ),
        (
            "lane.sequence.step.append",
            &["lane.sequence.step.append", "project", "delivery", "1"],
            false,
        ),
        (
            "lane.sequence.step.insert",
            &[
                "lane.sequence.step.insert",
                "project",
                "delivery",
                "1",
                "step-1",
            ],
            false,
        ),
        (
            "lane.sequence.step.remove",
            &[
                "lane.sequence.step.remove",
                "project",
                "delivery",
                "1",
                "step-1",
            ],
            true,
        ),
        (
            "lane.sequence.assess",
            &["lane.sequence.assess", "project", "delivery", "lead-1"],
            false,
        ),
        (
            "lane.sequence.promote-stage",
            &["lane.sequence.promote-stage", "project", "delivery"],
            false,
        ),
        (
            "lane.sequence.handoff",
            &["lane.sequence.handoff", "project", "delivery"],
            false,
        ),
        (
            "lane.checkin.answer",
            &[
                "lane.checkin.answer",
                "project",
                "chk-1",
                "continue",
                "--reason",
                "go",
            ],
            true,
        ),
        (
            "lane.wakeup.acknowledge",
            &["lane.wakeup.acknowledge", "project", "wu-1"],
            true,
        ),
        (
            "lane.sequence.authorize",
            &[
                "lane.sequence.authorize",
                "project",
                "delivery",
                "1",
                "--reason",
                "go",
            ],
            true,
        ),
        (
            "lane.sequence.revoke",
            &[
                "lane.sequence.revoke",
                "project",
                "delivery",
                "1",
                "--reason",
                "stop",
            ],
            false,
        ),
        (
            "lane.status",
            &["lane.status", "project", "delivery", "open"],
            true,
        ),
        ("milestone.list", &["milestone.list", "project"], true),
        ("milestone.get", &["milestone.get", "project", "ms-1"], true),
        (
            "milestone.add",
            &["milestone.add", "project", "--request-id", "req-1"],
            false,
        ),
        (
            "milestone.edit",
            &["milestone.edit", "project", "ms-1", "1"],
            false,
        ),
        (
            "milestone.lane.add",
            &["milestone.lane.add", "project", "ms-1", "1", "delivery"],
            true,
        ),
        (
            "milestone.lane.remove",
            &[
                "milestone.lane.remove",
                "project",
                "ms-1",
                "1",
                "delivery",
                "--reason",
                "drop",
            ],
            true,
        ),
        (
            "milestone.reopen",
            &[
                "milestone.reopen",
                "project",
                "ms-1",
                "1",
                "--reason",
                "reopen",
            ],
            true,
        ),
        (
            "milestone.activate",
            &["milestone.activate", "project", "ms-1", "1"],
            true,
        ),
        (
            "milestone.cancel",
            &[
                "milestone.cancel",
                "project",
                "ms-1",
                "1",
                "--reason",
                "cancel",
            ],
            true,
        ),
        (
            "milestone.close",
            &[
                "milestone.close",
                "project",
                "ms-1",
                "1",
                "--outcome",
                "checked",
                "--reason",
                "ok",
            ],
            true,
        ),
        ("milestone.wakeups", &["milestone.wakeups", "project"], true),
        (
            "milestone.wakeup.acknowledge",
            &["milestone.wakeup.acknowledge", "project", "mw-1"],
            true,
        ),
        ("item.list", &["item.list", "project"], true),
        (
            "item.add",
            &["item.add", "project", "papercut", "Title"],
            false,
        ),
        (
            "item.edit",
            &["item.edit", "project", "item-1", "Title"],
            false,
        ),
        (
            "item.park",
            &["item.park", "project", "item-1", "later"],
            true,
        ),
        (
            "item.drop",
            &["item.drop", "project", "item-1", "--reason", "obsolete"],
            true,
        ),
        ("item.reopen", &["item.reopen", "project", "item-1"], true),
        ("item.promote", &["item.promote", "project", "item-1"], true),
        ("task.add", &["task.add", "project"], false),
        ("decision.list", &["decision.list", "project"], true),
        (
            "decision.add",
            &[
                "decision.add",
                "project",
                "Question?",
                "--option",
                "a=Alpha",
                "--option",
                "b=Beta",
            ],
            true,
        ),
        (
            "decision.answer",
            &[
                "decision.answer",
                "project",
                "d-1",
                "a",
                "--relayed",
                "Alpha",
            ],
            true,
        ),
    ];

    #[test]
    fn every_planning_subcommand_parses_within_a_small_debug_thread_stack() {
        use std::collections::BTreeSet;

        use clap::{Command, Subcommand};

        // Keep well below the 2 MiB default test thread stack so new verbs fail
        // this guard before causing SIGABRT across unrelated CLI tests.
        const GUARD_STACK_BYTES: usize = 512 * 1024;

        let defined: BTreeSet<String> = Planning::augment_subcommands(Command::new("nucleus"))
            .get_subcommands()
            .map(|sub| sub.get_name().to_owned())
            .collect();
        let covered: BTreeSet<String> = PLANNING_PARSER_GUARD_CASES
            .iter()
            .map(|(name, _, _)| (*name).into())
            .collect();
        assert_eq!(
            defined, covered,
            "every planning subcommand must be covered by the small-stack parser guard"
        );

        std::thread::Builder::new()
            .stack_size(GUARD_STACK_BYTES)
            .spawn(|| {
                for &(name, args, build_request) in PLANNING_PARSER_GUARD_CASES {
                    let parsed =
                        Cli::try_parse_from(std::iter::once("nucleus").chain(args.iter().copied()))
                            .unwrap_or_else(|error| panic!("{name}: {error}"));
                    let Action::Planning(action) = parsed.action else {
                        panic!("{name}: expected planning action");
                    };
                    let _ = action.uses_ticket();
                    if build_request {
                        action
                            .request()
                            .unwrap_or_else(|error| panic!("{name}: {error}"));
                    }
                }
            })
            .expect("spawn small-stack CLI parser thread")
            .join()
            .expect("small-stack CLI parser thread panicked or overflowed");
    }
}

#[cfg(test)]
mod sequence_tests {
    use super::Action;
    use clap::Parser;
    use serde_json::json;
    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        action: Action,
    }
    #[test]
    fn sequence_commands_form_revision_fenced_requests() {
        let cli =
            Cli::try_parse_from(["nucleus", "lane.sequence.get", "project", "delivery"]).unwrap();
        let (method, path, _) = cli.action.request().unwrap();
        assert_eq!(method, reqwest::Method::GET);
        assert_eq!(path, "/v1/planning/project/lanes/delivery/sequence");
        let cli = Cli::try_parse_from([
            "nucleus",
            "lane.sequence.authorize",
            "project",
            "delivery",
            "3",
            "--reason",
            "go",
            "--relayed",
            "Please proceed",
        ])
        .unwrap();
        let (_, path, body) = cli.action.request().unwrap();
        assert!(path.ends_with("/sequence/authorizations"));
        assert_eq!(
            body.unwrap(),
            json!({"revision":3,"reason":"go","relayed":"Please proceed"})
        );
    }
    #[test]
    fn checkin_answer_uses_the_bound_project_and_records_the_relay() {
        let cli = Cli::try_parse_from([
            "nucleus",
            "lane.checkin.answer",
            "checkin-123",
            "redirect",
            "--reason",
            "Start with verification",
            "--relayed",
            "Redirect this to start with verification.",
        ])
        .unwrap();
        let (method, path, body) = cli.action.request().unwrap();
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/planning-current/checkins/checkin-123/answer");
        assert_eq!(
            body.unwrap(),
            json!({
                "optionId": "redirect",
                "reason": "Start with verification",
                "relayed": "Redirect this to start with verification.",
            })
        );
    }
}
