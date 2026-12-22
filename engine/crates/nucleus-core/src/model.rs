use std::{collections::BTreeSet, fmt, num::NonZeroU64, path::PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::profiles::{BoundProfile, Profile, model_key};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Working,
    ReportReady,
    Blocked,
    Error,
    Reviewing,
    Merging,
    Closing,
    Done,
    Cancelled,
}

impl Phase {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }

    pub(crate) const fn role(self) -> Option<Role> {
        match self {
            Self::Working => Some(Role::Worker),
            Self::Reviewing => Some(Role::Reviewer),
            Self::Queued
            | Self::ReportReady
            | Self::Blocked
            | Self::Error
            | Self::Merging
            | Self::Closing
            | Self::Done
            | Self::Cancelled => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Worker,
    Reviewer,
}

impl Role {
    pub(crate) const fn other(self) -> Self {
        match self {
            Self::Worker => Self::Reviewer,
            Self::Reviewer => Self::Worker,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    Brief,
    ReviewEntry,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuePriority {
    // Promoted sorts ahead of Normal in BTreeSet capacity waiters.
    Promoted,
    #[default]
    Normal,
}

impl QueuePriority {
    #[must_use]
    pub const fn is_promoted(self) -> bool {
        matches!(self, Self::Promoted)
    }

    #[must_use]
    pub const fn is_normal(&self) -> bool {
        matches!(self, Self::Normal)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub id: String,
    pub reference: String,
    pub repository: String,
    pub base: String,
    pub entry: Entry,
    #[serde(default)]
    pub origin_thread: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Brief {
    pub text: String,
    pub version: u64,
    pub digest: [u8; 32],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_notice_projects: Vec<String>,
}

impl Brief {
    pub(crate) fn new(text: String, version: u64) -> Self {
        let digest = Sha256::digest(text.as_bytes()).into();
        Self {
            text,
            version,
            digest,
            worker_notice_projects: Vec::new(),
        }
    }

    /// A title supplied in the brief's YAML frontmatter.
    #[must_use]
    pub fn declared_title(&self) -> Option<String> {
        let front = Self::frontmatter(&self.text).ok()??;
        let values: yaml_serde::Value = yaml_serde::from_str(front).ok()?;
        values.get("title")?.as_str().map(str::to_owned)
    }

    pub(crate) fn frontmatter(text: &str) -> Result<Option<&str>, ()> {
        let Some((first, body)) = text.split_once('\n') else {
            return Ok(None);
        };
        if first.trim_end_matches('\r') != "---" {
            return Ok(None);
        }
        let mut offset = 0;
        for line in body.split_inclusive('\n') {
            if line.trim_end_matches(['\r', '\n']) == "---" {
                return Ok(Some(&body[..offset]));
            }
            offset += line.len();
        }
        Err(())
    }
}

/// A full GitHub commit SHA, normalized to lowercase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Head(String);

impl Head {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Head {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for Head {
    type Err = InvalidHead;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            Ok(Self(value.to_ascii_lowercase()))
        } else {
            Err(InvalidHead)
        }
    }
}

impl TryFrom<String> for Head {
    type Error = InvalidHead;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Head> for String {
    fn from(value: Head) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidHead;

impl fmt::Display for InvalidHead {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("expected a full 40-character commit SHA")
    }
}

impl std::error::Error for InvalidHead {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub url: String,
    pub head: Head,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Review {
    Approve,
    Changes,
}

/// The service resolves this against the authenticated caller and task's repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Authority {
    Planner { actor: String },
    Operator { actor: String },
}

impl Authority {
    pub(crate) const fn can_accept(&self, entry: Entry) -> bool {
        matches!(
            (self, entry),
            (Self::Operator { .. }, _) | (Self::Planner { .. }, Entry::Brief)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acceptance {
    pub authority: Authority,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Reviewed {
        head: Head,
        decision: Review,
        summary: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_code_defect: bool,
    },
    Accepted {
        head: Head,
        acceptance: Acceptance,
    },
}

impl Verdict {
    pub(crate) fn approves(&self, entry: Entry, target: &Head) -> bool {
        match self {
            Self::Reviewed {
                head,
                decision: Review::Approve,
                ..
            } => head == target,
            Self::Accepted { head, acceptance } => {
                head == target && acceptance.authority.can_accept(entry)
            }
            Self::Reviewed {
                decision: Review::Changes,
                ..
            } => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Question {
    DirtyReview {
        paths: String,
        recovery: String,
    },
    Work {
        prompt: String,
        options: Vec<String>,
    },
    Retry {
        role: Role,
    },
    BatchExceptions {
        head: Head,
        prompt: String,
    },
    Accept {
        head: Head,
    },
    Allowance {
        used_ms: u64,
        limit_ms: u64,
    },
    Repair(Repair),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OpenQuestion {
    pub(crate) head: Option<Head>,
    pub(crate) question: Question,
    #[serde(default)]
    pub(crate) delivery: Option<QuestionDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) operator_decline: Option<OperatorDecline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) operator_decline_planner: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorDecline {
    NoticePending,
    Notified,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionDelivery {
    pub thread: String,
    pub command: String,
    pub payload: String,
    pub last_send_at_ms: Option<u64>,
}

impl fmt::Debug for QuestionDelivery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QuestionDelivery")
            .field("thread", &self.thread)
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

impl OpenQuestion {
    pub(crate) fn outdated_at(&self, head: &Head) -> bool {
        self.head.as_ref() != Some(head)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repair {
    PullRequestUnavailable,
    WorkspaceHeadMismatch,
    RevisionHasSameHead,
    MergeBlocked,
    MergeUnconfirmed,
    /// A lost merge response bars another send. The operator answers.
    MergeUnanswered,
    /// GitHub returned a merge receipt that conflicts with the verified PR state.
    MergeReceiptContradicted,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<HoldBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    /// Set when the planner released a task hold while the worker's run had not
    /// reported yet. The run keeps its credential, and its acknowledgement
    /// resumes the worker with `release_note`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub released: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_note: Option<String>,
}

impl Hold {
    /// Deterministic identity for this recorded hold instance.
    #[must_use]
    pub fn identity(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(b"nucleus-merge-hold-v1\0");
        match self.by {
            Some(HoldBy::Operator) => digest.update(b"operator\0"),
            Some(HoldBy::Planner) => digest.update(b"planner\0"),
            None => digest.update(b"none\0"),
        }
        if let Some(actor) = &self.actor {
            let len = u64::try_from(actor.len()).unwrap_or(u64::MAX);
            digest.update([1]);
            digest.update(len.to_be_bytes());
            digest.update(actor.as_bytes());
        } else {
            digest.update([0]);
        }
        if let Some(since_ms) = self.since_ms {
            digest.update([1]);
            digest.update(since_ms.to_be_bytes());
        } else {
            digest.update([0]);
        }
        let len = u64::try_from(self.reason.len()).unwrap_or(u64::MAX);
        digest.update(len.to_be_bytes());
        digest.update(self.reason.as_bytes());
        format!("mh_{}", hex::encode(digest.finalize()))
    }

    /// Whether this hold was placed by the operator.
    #[must_use]
    pub const fn is_operator_owned(&self) -> bool {
        matches!(self.by, Some(HoldBy::Operator))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldBy {
    Operator,
    Planner,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Report {
    Work(WorkReport),
    BaseFailure(BaseFailureReport),
    WaveComplete(crate::batch::WaveComplete),
    ReportReady(ReportDelivery),
    Blocked(ReportFailure),
    Error(ReportFailure),
    Review {
        head: Head,
        decision: Review,
        summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        finding_titles: Vec<String>,
        /// No finding needs a code change, so the worker may answer at this head.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_code_defect: bool,
    },
    Question {
        prompt: String,
        options: Vec<String>,
    },
}

/// A worker's PR and optional evidence about the work performed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkReport {
    #[serde(flatten)]
    pub pull_request: PullRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The worker's declaration about published code. Only an explicit `false`
    /// lets the same head answer a change request or check failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_changed: Option<bool>,
}

impl From<PullRequest> for WorkReport {
    fn from(pull_request: PullRequest) -> Self {
        Self {
            pull_request,
            summary: None,
            code_changed: None,
        }
    }
}

/// A worker's declaration that gating CI checks are failing deterministically
/// because of the base branch rather than this task's diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseFailureReport {
    /// The broken base-branch commit SHA observed at `origin/<base>`.
    pub base_head: Head,
    /// Evidence of the deterministic base failure (failing checks, cause on
    /// base, and any known fix PR or issue).
    pub summary: String,
    /// Optional pull request URL in the same repository carrying the base fix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_url: Option<String>,
}

/// Durable record of a deterministic base-branch failure awaiting a published fix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseFailureWait {
    /// The broken base-branch commit SHA that the worker observed failing.
    pub base_head: Head,
    /// Worker-supplied evidence of the deterministic base failure.
    pub summary: String,
    /// Optional canonical pull request URL in the same repository carrying the base fix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_url: Option<String>,
}

/// An exact version and digest of a durable lane document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportArtifact {
    pub key: String,
    pub version: u64,
    pub digest: String,
}

/// The worker's findings and optional lane artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportDelivery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<ReportArtifact>,
    #[serde(default)]
    pub headline: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub head: Option<Head>,
}

/// A report-only turn that could not deliver its qualification record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportFailure {
    pub summary: String,
    #[serde(default)]
    pub headline: Option<String>,
    #[serde(default)]
    pub head: Option<Head>,
}

impl Report {
    pub(crate) fn source_head(&self) -> Option<&Head> {
        match self {
            Self::ReportReady(delivery) => delivery.head.as_ref(),
            Self::Blocked(failure) | Self::Error(failure) => failure.head.as_ref(),
            _ => None,
        }
    }
}

/// The accepted report and its exact owner decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportAcceptance {
    pub version: i64,
    pub artifact: ReportArtifact,
    pub owner: Acceptance,
}

/// Durable task-scoped report routing and delivery custody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportTask {
    pub project: String,
    #[serde(default)]
    pub lane: Option<String>,
    #[serde(default)]
    pub planning_base: Option<Head>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub baselines: Vec<ReportArtifact>,
    #[serde(default)]
    pub instruction: Option<String>,
    #[serde(default)]
    pub delivery: Option<ReportDelivery>,
    #[serde(default)]
    pub failure: Option<String>,
    #[serde(default)]
    pub notice_attempted: bool,
    #[serde(default)]
    pub acceptance: Option<ReportAcceptance>,
    #[serde(default)]
    pub reported_heads: Vec<Head>,
    #[serde(default)]
    pub(crate) receipts: Vec<ReportReceipt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReportReceipt {
    pub(crate) instance: String,
    pub(crate) credential: CredentialDigest,
    pub(crate) report: Report,
}

/// Only the digest of the bearer is stored. Its debug form is safe for diagnostics.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CredentialDigest(pub(crate) [u8; 32]);

impl fmt::Debug for CredentialDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialDigest([redacted])")
    }
}

/// Inputs for forming a new reservation. The task assigns its own identity.
#[derive(Clone)]
pub struct LaunchInputs {
    pub thread: String,
    pub started_at: u64,
    pub input: String,
    pub scratch: Option<PathBuf>,
}

impl fmt::Debug for LaunchInputs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LaunchInputs")
            .field("thread", &self.thread)
            .finish_non_exhaustive()
    }
}

/// Returned once when a run is reserved. The caller prepares the owner-only ticket.
pub struct CallbackCredential(pub(crate) [u8; 32]);

impl CallbackCredential {
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for CallbackCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CallbackCredential([redacted])")
    }
}

/// The first send and any verified replay use these same inputs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedLaunch {
    pub instance: String,
    pub thread: String,
    pub role: Role,
    pub label: String,
    pub started_at: u64,
    pub(crate) credential: CredentialDigest,
    pub input: String,
    pub review_head: Option<Head>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_root_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile: Option<BoundProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) subscription_group: Option<String>,
}

impl PreparedLaunch {
    #[must_use]
    pub fn profile(&self) -> Option<&Profile> {
        self.profile.as_ref().map(|bound| &bound.selected)
    }

    #[must_use]
    pub fn subscription_group(&self) -> Option<&str> {
        self.subscription_group.as_deref()
    }
}

impl fmt::Debug for PreparedLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedLaunch")
            .field("instance", &self.instance)
            .field("thread", &self.thread)
            .field("role", &self.role)
            .field("label", &self.label)
            .field("review_head", &self.review_head)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub(crate) launch: PreparedLaunch,
    pub(crate) report: Option<Report>,
    pub(crate) revoked: bool,
    #[serde(default)]
    pub(crate) preparing_stalled: bool,
    #[serde(default)]
    pub(crate) last_send_at_ms: Option<u64>,
    #[serde(default)]
    pub(crate) rejected_awaiting_archive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) report_reminder_for: Option<String>,
}

impl Run {
    #[must_use]
    pub fn launch(&self) -> &PreparedLaunch {
        &self.launch
    }

    #[must_use]
    pub const fn report(&self) -> Option<&Report> {
        self.report.as_ref()
    }

    #[must_use]
    pub const fn revoked(&self) -> bool {
        self.revoked
    }

    #[must_use]
    pub const fn preparing_stalled(&self) -> bool {
        self.preparing_stalled
    }

    #[must_use]
    pub const fn last_send_at_ms(&self) -> Option<u64> {
        self.last_send_at_ms
    }

    /// Check a callback against this exact, unrevoked reservation.
    #[must_use]
    pub fn authenticates(&self, instance: &str, credential: &[u8; 32]) -> bool {
        use subtle::ConstantTimeEq;

        let digest: [u8; 32] = Sha256::digest(credential).into();
        !self.revoked
            && self.launch.instance == instance
            && bool::from(self.launch.credential.0.ct_eq(&digest))
    }

    /// A definite rejection still requires confirmation of reviewer archival.
    #[must_use]
    pub const fn rejected_awaiting_archive(&self) -> bool {
        self.rejected_awaiting_archive
    }

    #[must_use]
    pub fn report_reminder_for(&self) -> Option<&str> {
        self.report_reminder_for.as_deref()
    }
}

/// The accepted blocked acknowledgements of held workers, one receipt per run.
/// Boxed inside `Threads`, so the task's futures stay under the large-future limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Acknowledgements(Vec<ReportReceipt>);

impl Acknowledgements {
    pub(crate) fn push(&mut self, receipt: ReportReceipt) {
        self.0.push(receipt);
    }

    pub(crate) fn find(&self, instance: &str) -> Option<&ReportReceipt> {
        self.0.iter().find(|receipt| receipt.instance == instance)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Threads {
    /// The subscription and reset observed on the most recently settled role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_provider_limit: Option<String>,
    pub(crate) worker: Option<String>,
    pub(crate) reviewer: Option<String>,
    pub(crate) launch_sequence: u64,
    // Keep profile payloads out of task snapshots held across scheduler awaits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) worker_profile: Option<Box<BoundProfile>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer_profile: Option<Box<BoundProfile>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) earlier_worker_models: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) rotated_workers: BTreeSet<String>,

    /// External contributor evidence belongs to the same durable role history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_author: Option<Box<ReviewAuthor>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) complexity_raised_at: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) applied_review_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_patch: Option<Box<ReviewPatch>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) wave_review_head: Option<Head>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) batch_approval_instance: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) batch_exceptions_accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) same_head_revision_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) settled_scratch: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) missing_report_from: Option<String>,
    /// Accepted blocked acknowledgements of held workers. A run revoked by a release
    /// or a later turn is gone, so a lost-reply retry replays against these receipts.
    /// Boxed, so the task's futures stay under the large-future limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) acknowledgements: Option<Box<Acknowledgements>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) earlier_scratch: std::collections::BTreeMap<u64, PathBuf>,
}

impl Threads {
    #[must_use]
    pub fn get(&self, role: Role) -> Option<&str> {
        match role {
            Role::Worker => self.worker.as_deref(),
            Role::Reviewer => self.reviewer.as_deref(),
        }
    }

    #[must_use]
    pub fn profile(&self, role: Role) -> Option<&Profile> {
        self.bound_profile(role).map(|bound| &bound.selected)
    }

    pub(crate) fn bound_profile(&self, role: Role) -> Option<&BoundProfile> {
        match role {
            Role::Worker => self.worker_profile.as_deref(),
            Role::Reviewer => self.reviewer_profile.as_deref(),
        }
    }

    /// Former batch roles whose native threads still have checkout custody.
    pub fn rotated_workers(&self) -> impl Iterator<Item = &str> {
        self.rotated_workers.iter().map(String::as_str)
    }

    /// The ended run whose report a replacement assignment should recover.
    #[must_use]
    pub fn missing_report_from(&self) -> Option<&str> {
        self.missing_report_from.as_deref()
    }

    pub(crate) fn bind(&mut self, launch: &PreparedLaunch) {
        let (thread, profile) = match launch.role {
            Role::Worker => (&mut self.worker, &mut self.worker_profile),
            Role::Reviewer => (&mut self.reviewer, &mut self.reviewer_profile),
        };
        if thread.as_ref() != Some(&launch.thread) || launch.profile.is_some() {
            if launch.role == Role::Worker
                && let Some(model) = profile
                    .as_ref()
                    .and_then(|bound| model_key(&bound.selected.model))
            {
                self.earlier_worker_models.insert(model);
            }
            *profile = launch.profile.clone().map(Box::new);
        }
        *thread = Some(launch.thread.clone());
    }
}

/// The patch at the head currently approved, and the original published review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewPatch {
    pub(crate) head: Head,
    pub(crate) base: Head,
    pub(crate) reviewed_head: Head,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RefreshApproval {
    pub(crate) patch: ReviewPatch,
    pub(crate) verdict: Verdict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkContinuation {
    pub(crate) instruction: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) refresh_approval: Option<Box<RefreshApproval>>,
    pub(crate) require_new_head_from: Option<Head>,
    /// A check failure can be a flake: that head may return once no gating check fails.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) checks_may_rerun: bool,
    /// Whether the worker may record a deterministic base failure during this continuation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) base_failure_allowed: bool,
    /// When set, the task waits for the published base fix before resuming the worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_failure: Option<BaseFailureWait>,
    /// The hold context a planner release queued for this turn. Re-issuing the
    /// instruction (for example after a base fix) keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) held_context: Option<String>,
}

/// Attested evidence of the models that contributed to an external PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthorDeclaration {
    pub models: Vec<String>,
    pub github_author: String,
    pub authoring_system: String,
    pub attested_by: String,
    pub provenance: String,
}

impl AuthorDeclaration {
    /// Whether `models` holds 1 to 16 concrete `provider/model` identifiers.
    #[must_use]
    pub fn models_valid(models: &[String]) -> bool {
        let bounded = |text: &str, limit| !text.trim().is_empty() && text.len() <= limit;
        (1..=16).contains(&models.len())
            && models.iter().all(|model| {
                bounded(model, 200)
                    && model
                        .split_once('/')
                        .is_some_and(|(provider, _)| !provider.trim().is_empty())
                    && model_key(model).is_some()
            })
    }

    fn is_valid(&self) -> bool {
        let bounded = |text: &str, limit| !text.trim().is_empty() && text.len() <= limit;
        Self::models_valid(&self.models)
            && bounded(&self.github_author, 100)
            && bounded(&self.authoring_system, 200)
            && bounded(&self.attested_by, 240)
            && bounded(&self.provenance, 4000)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewAuthor {
    head: Head,
    pub(crate) worker_head: Option<Head>,
    declaration: AuthorDeclaration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay: Option<AuthorRelay>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AuthorRelay {
    author: String,
    relayed: String,
}

/// Durable task state. Equality covers the stored fields used by write fences.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "StoredTask")]
pub struct Task {
    /// Display metadata from the linked planning item, excluded from task equality.
    #[serde(skip)]
    pub papercut_title: Option<String>,
    pub(crate) identity: Identity,
    pub(crate) brief: Brief,
    pub(crate) phase: Phase,
    pub(crate) threads: Threads,
    pub(crate) run: Option<Run>,
    pub(crate) pr: Option<PullRequest>,
    pub(crate) verdict: Option<Verdict>,
    pub(crate) attempts: u8,
    pub(crate) question: Option<OpenQuestion>,
    pub(crate) hold: Option<Hold>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) merge_hold: Option<Hold>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) work_continuation: Option<WorkContinuation>,
    #[serde(rename = "report_task", skip_serializing_if = "Option::is_none")]
    pub(crate) report_state: Option<ReportTask>,
    #[serde(default, skip_serializing_if = "QueuePriority::is_normal")]
    pub(crate) queue_priority: QueuePriority,
}

impl PartialEq for Task {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            papercut_title: _,
            identity,
            brief,
            phase,
            threads,
            run,
            pr,
            verdict,
            attempts,
            question,
            hold,
            merge_hold,
            work_continuation,
            report_state,
            queue_priority,
        } = self;
        identity == &other.identity
            && brief == &other.brief
            && phase == &other.phase
            && threads == &other.threads
            && run == &other.run
            && pr == &other.pr
            && verdict == &other.verdict
            && attempts == &other.attempts
            && question == &other.question
            && hold == &other.hold
            && merge_hold == &other.merge_hold
            && work_continuation == &other.work_continuation
            && report_state == &other.report_state
            && queue_priority == &other.queue_priority
    }
}

impl Eq for Task {}

#[derive(Deserialize)]
struct StoredTask {
    identity: Identity,
    brief: Brief,
    phase: Phase,
    threads: Threads,
    run: Option<Run>,
    pr: Option<PullRequest>,
    verdict: Option<Verdict>,
    attempts: u8,
    question: Option<OpenQuestion>,
    hold: Option<Hold>,
    merge_hold: Option<Hold>,
    #[serde(default)]
    work_continuation: Option<WorkContinuation>,
    #[serde(rename = "report_task")]
    report_state: Option<ReportTask>,
    #[serde(default)]
    batch_lifecycle: bool,
    #[serde(default)]
    queue_priority: QueuePriority,
}

impl TryFrom<StoredTask> for Task {
    type Error = String;

    fn try_from(stored: StoredTask) -> Result<Self, Self::Error> {
        let digest: [u8; 32] = Sha256::digest(stored.brief.text.as_bytes()).into();
        if stored.brief.digest != digest {
            return Err(format!(
                "stored brief digest does not match the text for task {}",
                stored.identity.id
            ));
        }
        if matches!(&stored.verdict, Some(Verdict::Accepted { acceptance, .. }) if !acceptance.authority.can_accept(stored.identity.entry))
        {
            return Err("stored acceptance is not authorized for this task entry".into());
        }
        let needs_report_state = match stored.phase {
            Phase::ReportReady => true,
            Phase::Blocked | Phase::Error => !stored.batch_lifecycle,
            _ => false,
        };
        if (needs_report_state && stored.report_state.is_none())
            || stored.report_state.as_ref().is_some_and(|report| {
                stored.identity.entry != Entry::Brief
                    || stored.pr.is_some()
                    || stored.verdict.is_some()
                    || matches!(
                        stored.phase,
                        Phase::Reviewing | Phase::Merging | Phase::Closing
                    )
                    || report.lane.is_some() != report.planning_base.is_some()
                    || (stored.phase == Phase::ReportReady
                        && (report.lane.is_none() || report.delivery.is_none()))
                    || (stored.phase == Phase::Done
                        && if report.lane.is_some() {
                            report.acceptance.is_none()
                        } else {
                            report.delivery.is_none()
                        })
            })
        {
            return Err("stored report-only delivery does not match its task".into());
        }
        if stored.attempts > 3 {
            return Err("stored attempt count exceeds the retry limit".into());
        }
        if stored.threads.review_author.as_ref().is_some_and(|author| {
            stored.identity.entry != Entry::ReviewEntry || !author.declaration.is_valid()
        }) {
            return Err("stored author declaration does not match its review entry".into());
        }
        if stored.question.as_ref().is_some_and(|open| {
            open.operator_decline.is_some()
                && match &open.question {
                    Question::Accept { head } => {
                        stored.identity.entry != Entry::ReviewEntry
                            || open.head.as_ref() != Some(head)
                    }
                    Question::Repair(
                        Repair::MergeUnanswered | Repair::MergeReceiptContradicted,
                    ) => open.head.is_none(),
                    _ => true,
                }
        }) {
            return Err("stored operator decline does not match its acceptance question".into());
        }
        if stored.run.as_ref().is_some_and(|run| {
            let role = run.launch.role;
            (!run.revoked && stored.phase.role() != Some(role))
                || (role == Role::Reviewer) != run.launch.review_head.is_some()
                || stored.threads.get(role.other()) == Some(run.launch.thread.as_str())
                || (run.last_send_at_ms.is_some()
                    && stored.threads.get(role) != Some(run.launch.thread.as_str()))
                || (run.rejected_awaiting_archive
                    && (!run.revoked || role != Role::Reviewer || run.last_send_at_ms.is_none()))
                || run.launch.instance
                    != format!(
                        "task-{}-run-{}",
                        stored.identity.id, stored.threads.launch_sequence
                    )
        }) {
            return Err("stored run does not match its task reservation".into());
        }
        Ok(Self {
            papercut_title: None,
            identity: stored.identity,
            brief: stored.brief,
            phase: stored.phase,
            threads: stored.threads,
            run: stored.run,
            pr: stored.pr,
            verdict: stored.verdict,
            attempts: stored.attempts,
            question: stored.question,
            hold: stored.hold,
            merge_hold: stored.merge_hold,
            work_continuation: stored.work_continuation,
            report_state: stored.report_state,
            queue_priority: stored.queue_priority,
        })
    }
}

impl Task {
    #[must_use]
    pub fn new(identity: Identity, brief: String, pr: Option<PullRequest>) -> Self {
        let phase = match identity.entry {
            Entry::Brief => Phase::Queued,
            Entry::ReviewEntry => Phase::Reviewing,
        };
        let queue_priority = crate::profiles::BriefPolicy::parse(&brief)
            .ok()
            .and_then(|policy| policy.priority)
            .unwrap_or_default();
        Self {
            identity,
            papercut_title: None,
            brief: Brief::new(brief, 1),
            phase,
            threads: Threads::default(),
            run: None,
            pr,
            verdict: None,
            attempts: 0,
            question: None,
            hold: None,
            merge_hold: None,
            work_continuation: None,
            report_state: None,
            queue_priority,
        }
    }

    /// Pin the registered destinations resolved by the admitting service.
    pub fn set_worker_notice_projects(&mut self, projects: Vec<String>) {
        self.brief.worker_notice_projects = projects;
    }

    /// Bind an author declaration to this review entry's original PR head.
    #[must_use]
    pub fn with_author_declaration(mut self, declaration: AuthorDeclaration) -> Option<Self> {
        if !self.can_declare_author_models() || !declaration.is_valid() {
            return None;
        }
        self.threads.review_author = Some(Box::new(ReviewAuthor {
            head: self.pr.as_ref()?.head.clone(),
            worker_head: None,
            declaration,
            relay: None,
        }));
        Some(self)
    }

    /// Record the operator's exact words and the planner who relayed them.
    pub fn record_author_relay(&mut self, author: String, relayed: String) {
        if let Some(review_author) = &mut self.threads.review_author {
            review_author.relay = Some(AuthorRelay { author, relayed });
        }
    }

    /// Author models can be recorded once, before this review entry launches.
    #[must_use]
    pub fn can_declare_author_models(&self) -> bool {
        self.identity.entry == Entry::ReviewEntry
            && self.phase == Phase::Reviewing
            && self.pr.is_some()
            && self.run.is_none()
            && self.question.is_none()
            && self.threads.launch_sequence == 0
            && self.threads.review_author.is_none()
    }

    pub(crate) fn known_author_models(&self) -> &[String] {
        self.threads
            .review_author
            .as_ref()
            .map_or(&[], |author| author.declaration.models.as_slice())
    }

    /// Return the external author evidence when the task head has known provenance.
    #[must_use]
    pub fn review_author(&self) -> Option<&AuthorDeclaration> {
        let author = self.threads.review_author.as_ref()?;
        let head = &self.pr.as_ref()?.head;
        (head == &author.head || Some(head) == author.worker_head.as_ref())
            .then_some(&author.declaration)
    }

    /// Admit a report-only task, optionally with a delivery lane and its planning base.
    #[must_use]
    pub fn new_report_only(
        identity: Identity,
        brief: String,
        project: String,
        destination: Option<(String, Head)>,
    ) -> Self {
        let mut task = Self::new(identity, brief, None);
        let (lane, planning_base) = destination.unzip();
        task.report_state = Some(ReportTask {
            project,
            lane,
            planning_base,
            baselines: Vec::new(),
            instruction: None,
            delivery: None,
            failure: None,
            notice_attempted: false,
            acceptance: None,
            reported_heads: Vec::new(),
            receipts: Vec::new(),
        });
        task
    }

    /// Record the pinned read-only baseline artifacts admitted with a report-only task.
    pub fn set_report_baselines(&mut self, baselines: Vec<ReportArtifact>) {
        if let Some(report) = &mut self.report_state {
            report.baselines = baselines;
        }
    }

    /// The instruction to freeze in the next code worker assignment.
    #[must_use]
    pub fn work_instruction(&self) -> Option<&str> {
        self.work_continuation
            .as_ref()
            .map(|work| work.instruction.as_str())
    }

    /// Whether the worker may be rerunning failed checks, so the forge read
    /// needs the merge gate's view of them.
    #[must_use]
    pub fn awaits_check_rerun(&self) -> bool {
        self.phase == Phase::Working
            && self
                .work_continuation
                .as_ref()
                .is_some_and(|work| work.checks_may_rerun && work.base_failure.is_none())
    }

    /// Whether the current worker continuation permits reporting a deterministic base failure.
    #[must_use]
    pub fn allows_base_failure(&self) -> bool {
        self.phase == Phase::Working
            && self.pr.is_some()
            && self.work_continuation.as_ref().is_some_and(|work| {
                work.base_failure.is_none() && (work.base_failure_allowed || work.checks_may_rerun)
            })
    }

    /// Durable base-failure wait state, if the task is parked waiting for a published base fix.
    #[must_use]
    pub fn waiting_on_base_fix(&self) -> Option<&BaseFailureWait> {
        (self.phase == Phase::Working)
            .then(|| {
                self.work_continuation
                    .as_ref()
                    .and_then(|work| work.base_failure.as_ref())
            })
            .flatten()
    }

    /// The worker's report for the current same-head review round.
    #[must_use]
    pub fn same_head_revision_summary(&self) -> Option<&str> {
        self.threads.same_head_revision_summary.as_deref()
    }

    /// Read the report-only delivery state, if the task opted in at admission.
    #[must_use]
    pub const fn report_task(&self) -> Option<&ReportTask> {
        self.report_state.as_ref()
    }

    /// Findings delivered directly to the origin thread at Done.
    #[must_use]
    pub fn text_report(&self) -> Option<&ReportDelivery> {
        self.report_state
            .as_ref()
            .filter(|report| self.phase == Phase::Done && report.lane.is_none())?
            .delivery
            .as_ref()
    }

    /// Fence the initial planner notification before attempting native delivery.
    pub fn mark_report_notice_attempted(&mut self) {
        if self.phase == Phase::ReportReady
            && let Some(report) = &mut self.report_state
        {
            report.notice_attempted = true;
        }
    }

    /// Open the planner notice for a newly settled revision of the artifact.
    pub fn reopen_report_notice(&mut self) {
        if self.phase == Phase::ReportReady
            && let Some(report) = &mut self.report_state
        {
            report.notice_attempted = false;
        }
    }

    #[must_use]
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    #[must_use]
    pub fn brief(&self) -> &Brief {
        &self.brief
    }

    #[must_use]
    pub const fn phase(&self) -> Phase {
        self.phase
    }

    #[must_use]
    pub fn threads(&self) -> &Threads {
        &self.threads
    }

    #[must_use]
    pub const fn run(&self) -> Option<&Run> {
        self.run.as_ref()
    }

    #[must_use]
    pub const fn pull_request(&self) -> Option<&PullRequest> {
        self.pr.as_ref()
    }

    #[must_use]
    pub const fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }

    #[must_use]
    pub const fn attempts(&self) -> u8 {
        self.attempts
    }

    #[must_use]
    pub fn question(&self) -> Option<&Question> {
        self.question.as_ref().map(|open| &open.question)
    }

    /// Open the planner's question before another run can start.
    pub fn ask_allowance(&mut self, used_ms: u64, limit_ms: u64) -> bool {
        if self.phase.is_terminal()
            || self.hold.is_some()
            || self.question.is_some()
            || self
                .run
                .as_ref()
                .is_some_and(|run| run.revoked() || run.last_send_at_ms().is_some())
        {
            return false;
        }
        self.discard_refresh_approval();
        self.question = Some(OpenQuestion {
            head: self.pr.as_ref().map(|pr| pr.head.clone()),
            question: Question::Allowance { used_ms, limit_ms },
            delivery: None,
            operator_decline: None,
            operator_decline_planner: None,
        });
        true
    }

    /// Clear the allowance question after its measured stop no longer applies.
    pub fn clear_allowance_question(&mut self) -> bool {
        if !matches!(self.question(), Some(Question::Allowance { .. })) {
            return false;
        }
        self.question = None;
        true
    }

    /// Whether the task has ever reserved a run.
    #[must_use]
    pub const fn has_reserved_run(&self) -> bool {
        self.threads.launch_sequence > 0
    }

    /// The head of an open question which only the operator answers.
    #[must_use]
    pub fn operator_question(&self) -> Option<&Head> {
        let open = self.question.as_ref()?;
        match &open.question {
            Question::Accept { head } if self.identity.entry == Entry::ReviewEntry => Some(head),
            Question::Repair(Repair::MergeUnanswered | Repair::MergeReceiptContradicted) => {
                open.head.as_ref()
            }
            _ => None,
        }
    }

    /// Hand the operator an approved merge whose lost response bars another send.
    pub fn ask_operator_to_merge(&mut self, head: &Head) -> bool {
        self.ask_operator_merge(head, Repair::MergeUnanswered)
    }

    /// Hand the operator an approved merge whose positive receipt is contradicted by readback.
    pub fn ask_operator_about_merge_receipt(&mut self, head: &Head) -> bool {
        self.ask_operator_merge(head, Repair::MergeReceiptContradicted)
    }

    fn ask_operator_merge(&mut self, head: &Head, repair: Repair) -> bool {
        let closing_receipt = self.phase == Phase::Closing
            && repair == Repair::MergeReceiptContradicted
            && self.approves(head);
        if !(self.phase == Phase::Merging || closing_receipt)
            || self.run.is_some()
            || self.question.is_some()
            || self.pr.as_ref().is_none_or(|pr| pr.head != *head)
        {
            return false;
        }
        // Contradicted closeout returns to the existing merge question and retry path.
        self.phase = Phase::Merging;
        self.question = Some(OpenQuestion {
            head: Some(head.clone()),
            question: Question::Repair(repair),
            delivery: None,
            operator_decline: None,
            operator_decline_planner: None,
        });
        true
    }

    #[must_use]
    pub fn operator_decline(&self) -> Option<OperatorDecline> {
        self.question.as_ref()?.operator_decline
    }

    #[must_use]
    pub fn operator_decline_planner(&self) -> Option<&str> {
        self.question.as_ref()?.operator_decline_planner.as_deref()
    }

    /// Record a decline on the currently open operator question.
    pub fn decline_operator_question(
        &mut self,
        head: &Head,
        instructed_planner: Option<String>,
    ) -> bool {
        if self.operator_question() != Some(head) || self.operator_decline().is_some() {
            return false;
        }
        let Some(open) = &mut self.question else {
            return false;
        };
        open.operator_decline = Some(OperatorDecline::NoticePending);
        open.operator_decline_planner = instructed_planner;
        open.delivery = None;
        true
    }

    /// Mark the planner notice delivered, leaving the task parked on the decline.
    pub fn notify_operator_decline(&mut self) -> bool {
        let Some(open) = &mut self.question else {
            return false;
        };
        if open.operator_decline != Some(OperatorDecline::NoticePending) {
            return false;
        }
        open.operator_decline = Some(OperatorDecline::Notified);
        true
    }

    #[must_use]
    pub fn question_delivery(&self) -> Option<&QuestionDelivery> {
        self.question
            .as_ref()
            .and_then(|open| open.delivery.as_ref())
    }

    /// Bind the open question to one exact host request.
    /// Returns false when there is no open question to bind.
    pub fn bind_question_delivery(&mut self, delivery: QuestionDelivery) -> bool {
        let Some(question) = &mut self.question else {
            return false;
        };
        question.delivery = Some(delivery);
        true
    }

    /// Drop only the exact notice that was proven not delivered.
    pub fn clear_question_delivery(&mut self, command: &str) -> bool {
        let Some(question) = &mut self.question else {
            return false;
        };
        if question
            .delivery
            .as_ref()
            .is_none_or(|delivery| delivery.command != command)
        {
            return false;
        }
        question.delivery = None;
        true
    }

    #[must_use]
    pub const fn hold(&self) -> Option<&Hold> {
        self.hold.as_ref()
    }

    /// Return the outstanding brief-declared hold on the merge request.
    #[must_use]
    pub const fn merge_hold(&self) -> Option<&Hold> {
        self.merge_hold.as_ref()
    }

    #[must_use]
    pub const fn queue_priority(&self) -> QueuePriority {
        self.queue_priority
    }

    /// The weight the held brief declares. Every run of the task counts as it.
    #[must_use]
    pub fn weight(&self) -> crate::profiles::TaskWeight {
        crate::profiles::BriefPolicy::parse(&self.brief.text)
            .map(|policy| policy.weight())
            .unwrap_or_default()
    }

    pub fn set_queue_priority(&mut self, priority: QueuePriority) {
        self.queue_priority = priority;
    }

    pub(crate) fn approves(&self, head: &Head) -> bool {
        self.verdict
            .as_ref()
            .is_some_and(|verdict| verdict.approves(self.identity.entry, head))
    }

    pub(crate) fn changes_requested_at(&self, target: &Head) -> bool {
        matches!(&self.verdict, Some(Verdict::Reviewed { head, decision: Review::Changes, .. }) if head == target)
    }

    /// Whether a work report at this head answers a change request or check failure.
    pub(crate) fn revisits_head(&self, target: &Head) -> bool {
        self.changes_requested_at(target)
            || self.work_continuation.as_ref().is_some_and(|work| {
                work.checks_may_rerun && work.require_new_head_from.as_ref() == Some(target)
            })
    }

    /// Whether this report revisits a head without declaring that no code
    /// needed to change. Such a report still owes a new head.
    pub(crate) fn lacks_unchanged_declaration(&self, work: &WorkReport) -> bool {
        work.code_changed != Some(false) && self.revisits_head(&work.pull_request.head)
    }

    pub(crate) fn observe_pr(&mut self, pr: &PullRequest) {
        if self
            .question
            .as_ref()
            .is_some_and(|open| open.outdated_at(&pr.head))
        {
            self.question = None;
        }
        if self.pr.as_ref() != Some(pr) {
            self.attempts = 0;
            self.pr = Some(pr.clone());
            self.threads.same_head_revision_summary = None;
        }
    }
}
