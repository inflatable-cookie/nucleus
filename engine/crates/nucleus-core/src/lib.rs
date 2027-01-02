//! The task model and its decisions. Adapters supply observations and apply effects.

#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::allow_attributes, clippy::unreachable)
)]
pub mod batch;

pub mod acp;
mod command;
mod decision;
pub mod durability;
pub mod milestone_qa;
mod model;
pub mod profiles;
mod run_protocol;

pub use command::{Answer, Command, CommandError};
pub use decision::{
    Action, CheckState, CloseWorkspace, Forge, Host, Launch, Observation, Observed,
    PreStartCancelled, RetainedThread, RunState, RunnerShortage, ShortageFailure, ShortageLink,
    ShortageProof, StarvedJob, WaitReason, WorkflowRunRef, Workspace, decide,
};
pub use milestone_qa::{
    MilestoneQaEvaluation, MilestoneQaParseError, MilestoneQaRecord, MilestoneQaSlice,
    MilestoneQaVerdict, evaluate_milestone_qa_record, milestone_qa_evidence_problems,
    parse_milestone_qa_record,
};
pub use model::{
    Acceptance, AuthorDeclaration, Authority, BaseFailureReport, BaseFailureWait, Brief,
    CallbackCredential, Entry, Head, Hold, HoldBy, Identity, InvalidHead, LaunchInputs,
    OperatorDecline, Phase, PreparedLaunch, PullRequest, Question, QuestionDelivery, QueuePriority,
    Repair, Report, ReportAcceptance, ReportArtifact, ReportDelivery, ReportFailure, ReportTask,
    Review, Role, Run, Task, Threads, Verdict, WorkReport,
};
pub use run_protocol::{ReportKind, TICKET_COMMANDS};
