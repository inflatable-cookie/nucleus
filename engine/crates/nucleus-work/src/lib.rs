//! Own the default task worktrees beneath the configured work root.

#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::allow_attributes, clippy::unreachable)
)]

mod custody;
mod effigy;
mod git;
mod quarantine;
mod retire;
mod trash;

use std::path::PathBuf;

use longhorn_git_workspace::GitFailure;
use nucleus_core::InvalidHead;
use nucleus_store::StorageError;

pub use custody::{
    Checkout, Custody, Mutation, RetirementPermit, RetirementStep, WaveObservation, Worktrees,
    checkout_path, reused_checkout_path,
};
pub use effigy::{Effigy, EffigyOutcome};
pub use git::{CommitGraph, GitOperation, Landing};
pub use quarantine::{QuarantineFailure, prune_quarantines};
pub use retire::{CheckoutEntry, Retirement, TerminalWorkspace};
pub use trash::{
    TrashPrune, TrashPruneCursor, prune_trash, prune_trash_batch, trash_cleanup_obligation,
};

#[derive(Debug, thiserror::Error)]
pub enum WorkError {
    #[error("task ID cannot be used for a worktree name")]
    InvalidTaskId,
    #[error("path is occupied by a different checkout")]
    WrongCheckout,
    #[error("Git has not finished initializing the task checkout")]
    Initializing,
    #[error("the task checkout has no published Git index")]
    MissingIndex,
    #[error("the Git worktree is locked")]
    Locked,
    #[error("the task checkout is missing")]
    MissingCheckout,
    #[error("a previous quarantine still needs its checkout or branch checked")]
    QuarantinePending,
    #[error("could not rename the checkout into quarantine: {0}")]
    QuarantineMove(#[source] std::io::Error),
    #[error("the task branch already exists at another head")]
    WrongBranchHead,
    #[error("origin/{base} does not contain the landed commit of prerequisite {prerequisite}")]
    UnlandedPrerequisite { base: String, prerequisite: String },
    #[error("worktree path is not usable with Git")]
    InvalidPath,
    #[error("worktree filesystem operation failed")]
    Filesystem(#[from] std::io::Error),
    #[error("could not prune checkout trash ({0})")]
    TrashPrune(String),
    #[error("the work volume or layout cannot be verified")]
    Storage(#[from] StorageError),
    #[error("{command} failed in {directory:?} for repository {repository:?}: {source}")]
    Git {
        operation: GitOperation,
        command: String,
        directory: PathBuf,
        repository: PathBuf,
        #[source]
        source: GitFailure,
    },
    #[error("worktree head could not be read")]
    Head(#[from] InvalidHead),
    #[error("{0}")]
    NotUpdated(&'static str),
}
