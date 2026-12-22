use std::collections::{BTreeMap, BTreeSet};

use nucleus_core::{
    CheckState, Forge, Head, PreStartCancelled, PullRequest, RunnerShortage, ShortageFailure,
    ShortageLink, StarvedJob, WorkflowRunRef,
};
use serde::Deserialize;
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{AuthenticatedGitHubUser, ForgeError};

#[derive(Deserialize)]
pub(crate) struct Pull {
    pub(crate) number: i32,
    pub(crate) html_url: String,
    pub(crate) body: Option<String>,
    pub(crate) merged: bool,
    pub(crate) draft: Option<bool>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(crate) user: Option<AuthenticatedGitHubUser>,
    // REST can omit this hint. A merged pull still needs a verified commit.
    pub(crate) merge_commit_sha: Option<Head>,
    pub(crate) state: PullState,
    pub(crate) base: GitRef,
    pub(crate) head: GitRef,
}

impl Pull {
    pub(crate) fn forge(self, checks: CheckState) -> Result<Forge, ForgeError> {
        let pr = PullRequest {
            url: self.html_url,
            head: self.head.sha,
        };
        match (self.merged, self.state) {
            (true, PullState::Closed) => Ok(Forge::Merged {
                pr,
                commit: self.merge_commit_sha.ok_or(ForgeError::Incomplete)?,
            }),
            (false, PullState::Closed) => Ok(Forge::Closed(pr)),
            (false, PullState::Open) => Ok(Forge::Open { pr, checks }),
            (true, PullState::Open) => Err(ForgeError::Incomplete),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PullState {
    Open,
    Closed,
}

#[derive(Deserialize)]
pub(crate) struct GitRef {
    #[serde(rename = "ref")]
    pub(crate) branch: String,
    pub(crate) sha: Head,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(crate) repo: Option<RepoName>,
}

#[derive(Deserialize)]
pub(crate) struct RepoName {
    pub(crate) full_name: String,
}

#[derive(Deserialize)]
#[serde(transparent)]
pub(crate) struct GraphReply(Value);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Checks {
    is_draft: bool,
    mergeable: String,
    merge_state_status: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    review_decision: Option<String>,
    // GitHub may return null. Omitting a selected field is incomplete evidence.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    status_check_rollup: Option<Rollup>,
    /// Jobs confirmed to have had no runner.
    #[serde(skip)]
    pub(super) starved: Vec<StarvedJob>,
}

#[derive(Deserialize)]
struct Rollup {
    state: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    contexts: Option<CheckContexts>,
}

impl Rollup {
    // Called after the named gating checks have been confirmed ready.
    fn optional_explains(&self, expected: CheckResult) -> bool {
        let Some(contexts) = &self.contexts else {
            return false;
        };
        if contexts.page_info.has_next_page || contexts.nodes.iter().any(Option::is_none) {
            return false;
        }
        let mut required = false;
        let mut optional_match = false;
        for check in contexts.nodes.iter().flatten() {
            let (name, result) = check.result();
            if name.trim().is_empty() || result == CheckResult::Unknown {
                return false;
            }
            let is_required = check.is_required();
            if is_required && result != CheckResult::Passed {
                return false;
            }
            required |= is_required;
            let matched = match expected {
                CheckResult::Failed => {
                    matches!(result, CheckResult::Failed | CheckResult::PreStartCancelled)
                }
                other => result == other,
            };
            optional_match |= !is_required && matched;
        }
        required && optional_match
    }

    fn pending_is_optional(&self) -> bool {
        self.optional_explains(CheckResult::Pending)
    }

    fn failure_is_optional(&self) -> bool {
        self.optional_explains(CheckResult::Failed)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckContexts {
    page_info: CheckPage,
    nodes: Vec<Option<NamedCheck>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckPage {
    has_next_page: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckSteps {
    total_count: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckSuite {
    #[serde(default)]
    workflow_run: Option<WorkflowRun>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRun {
    #[serde(default)]
    database_id: Option<u64>,
    #[serde(default)]
    run_attempt: Option<u64>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum NamedCheck {
    #[serde(rename_all = "camelCase")]
    CheckRun {
        name: String,
        #[serde(default)]
        details_url: Option<String>,
        #[serde(default)]
        started_at: Option<String>,
        #[serde(default)]
        completed_at: Option<String>,
        #[serde(skip)]
        runner_evidence: Option<Box<RunnerEvidence>>,
        #[serde(deserialize_with = "Deserialize::deserialize")]
        conclusion: Option<String>,
        #[serde(rename = "isRequired")]
        required: bool,
        #[serde(default)]
        steps: Option<CheckSteps>,
        #[serde(default)]
        check_suite: Option<CheckSuite>,
    },
    StatusContext {
        context: String,
        state: String,
        #[serde(rename = "isRequired")]
        required: bool,
    },
}

impl NamedCheck {
    const fn is_required(&self) -> bool {
        match self {
            Self::CheckRun { required, .. } | Self::StatusContext { required, .. } => *required,
        }
    }

    fn workflow_run(&self) -> Option<WorkflowRunRef> {
        let Self::CheckRun { check_suite, .. } = self else {
            return None;
        };
        let run = check_suite.as_ref()?.workflow_run.as_ref()?;
        let run_id = run.database_id.filter(|id| *id > 0)?;
        let run_attempt = run.run_attempt.filter(|attempt| *attempt > 0)?;
        Some(WorkflowRunRef {
            run_id,
            run_attempt,
        })
    }

    fn pre_start_workflow_run(&self) -> Option<WorkflowRunRef> {
        let Self::CheckRun {
            conclusion, steps, ..
        } = self
        else {
            return None;
        };
        if conclusion.as_deref() != Some("CANCELLED") {
            return None;
        }
        if steps.as_ref().map(|steps| steps.total_count) != Some(0) {
            return None;
        }
        self.workflow_run()
    }

    fn started_ms(&self) -> Option<u64> {
        let Self::CheckRun { started_at, .. } = self else {
            return None;
        };
        timestamp_ms(started_at.as_deref()?)
    }

    fn completed_ms(&self) -> Option<u64> {
        let Self::CheckRun { completed_at, .. } = self else {
            return None;
        };
        timestamp_ms(completed_at.as_deref()?)
    }

    fn runner_candidate(&self, repository: &crate::Repository) -> Option<(WorkflowRunRef, u64)> {
        let Self::CheckRun { details_url, .. } = self else {
            return None;
        };
        let run = self.pre_start_workflow_run()?;
        let url = reqwest::Url::parse(details_url.as_deref()?).ok()?;
        if url.scheme() != "https" || url.host_str() != Some("github.com") {
            return None;
        }
        let path = url.path().split('/').skip(1).collect::<Vec<_>>();
        let ([owner, repo, "actions", "runs", run_id, "job", job_id]
        | [owner, repo, "runs", run_id, "jobs", job_id]) = path.as_slice()
        else {
            return None;
        };
        if !repository.matches(owner, repo) || run_id.parse::<u64>().ok()? != run.run_id {
            return None;
        }
        Some((run, job_id.parse().ok().filter(|id| *id > 0)?))
    }

    fn set_runner_evidence(&mut self, evidence: RunnerEvidence) {
        if let Self::CheckRun {
            runner_evidence, ..
        } = self
        {
            *runner_evidence = Some(Box::new(evidence));
        }
    }

    fn runner_evidence(&self) -> Option<&RunnerEvidence> {
        match self {
            Self::CheckRun {
                runner_evidence, ..
            } => runner_evidence.as_deref(),
            Self::StatusContext { .. } => None,
        }
    }

    fn result(&self) -> (&str, CheckResult) {
        use CheckResult::{Failed, Passed, Pending, PreStartCancelled, Unknown};
        match self {
            Self::CheckRun {
                name,
                conclusion,
                runner_evidence,
                ..
            } => (
                name,
                if matches!(runner_evidence.as_deref(), Some(RunnerEvidence::Stale)) {
                    Unknown
                } else if self.pre_start_workflow_run().is_some() {
                    PreStartCancelled
                } else {
                    match conclusion.as_deref() {
                        Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => Passed,
                        Some(
                            "ACTION_REQUIRED" | "CANCELLED" | "FAILURE" | "STALE"
                            | "STARTUP_FAILURE" | "TIMED_OUT",
                        ) => Failed,
                        None => Pending,
                        Some(_) => Unknown,
                    }
                },
            ),
            Self::StatusContext { context, state, .. } => (
                context,
                match state.as_str() {
                    "SUCCESS" => Passed,
                    "ERROR" | "FAILURE" => Failed,
                    "EXPECTED" | "PENDING" => Pending,
                    _ => Unknown,
                },
            ),
        }
    }
}

pub(super) enum RunnerEvidence {
    /// The facts belong to another attempt.
    Stale,
    /// When GitHub cancelled the job.
    Unavailable(u64),
    /// This check failed after those cancellations, for a reason tied to them.
    Failed {
        first_cancelled_ms: u64,
        last_cancelled_ms: u64,
        failure: ShortageFailure,
    },
}

/// A cancelled check that may never have had a runner.
pub(super) struct RunnerCandidate {
    pub(super) index: usize,
    pub(super) name: String,
    pub(super) run: WorkflowRunRef,
    pub(super) job_id: u64,
    pub(super) completed_ms: Option<u64>,
}

/// A failed check and when it started.
pub(super) struct FailedCheck {
    pub(super) index: usize,
    pub(super) name: String,
    pub(super) run: WorkflowRunRef,
    pub(super) started_ms: Option<u64>,
    pub(super) gating: bool,
}

/// Runner-shortage evidence gathered from the gating checks.
#[derive(Default)]
struct Shortages<'a> {
    checks: BTreeSet<&'a str>,
    runs: BTreeSet<WorkflowRunRef>,
    cancelled_ms: BTreeSet<u64>,
    /// Cancellations whose evidence couldn't be read.
    unconfirmed_ms: BTreeSet<u64>,
    failures: Vec<ShortageFailure>,
}

impl<'a> Shortages<'a> {
    /// Take a check that belongs to a shortage. Any other check is left alone.
    fn absorb(&mut self, name: &'a str, check: &NamedCheck) -> bool {
        let run = match check.runner_evidence() {
            Some(RunnerEvidence::Unavailable(at)) => {
                let Some(run) = check.pre_start_workflow_run() else {
                    return false;
                };
                self.cancelled_ms.insert(*at);
                run
            }
            Some(RunnerEvidence::Failed {
                first_cancelled_ms,
                last_cancelled_ms,
                failure,
            }) => {
                let times = if matches!(failure.link, ShortageLink::Unconfirmed(_)) {
                    &mut self.unconfirmed_ms
                } else {
                    &mut self.cancelled_ms
                };
                times.extend([*first_cancelled_ms, *last_cancelled_ms]);
                self.failures.push(failure.clone());
                failure.run
            }
            _ => return false,
        };
        self.runs.insert(run);
        self.checks.insert(name);
        true
    }

    fn unproven(&self) -> impl Iterator<Item = &str> {
        self.failures
            .iter()
            .filter(|failure| !matches!(failure.link, ShortageLink::Needs(_)))
            .map(|failure| failure.check.as_str())
    }

    fn state(
        self,
        checks_pending: bool,
        jobs: &[StarvedJob],
        cancelled_runs: &BTreeMap<&str, BTreeSet<WorkflowRunRef>>,
    ) -> Option<CheckState> {
        let confirmed = !self.cancelled_ms.is_empty();
        let times = if confirmed {
            &self.cancelled_ms
        } else {
            &self.unconfirmed_ms
        };
        let first_cancelled_ms = times.first().copied()?;
        let last_cancelled_ms = times.last().copied()?;
        // Rerunning a shortage's run also reruns its other cancelled jobs.
        let mut unexplained = PreStartCancelled {
            checks: Vec::new(),
            workflow_runs: Vec::new(),
            runner_shortage: None,
        };
        let mut unexplained_runs = BTreeSet::new();
        for (name, runs) in cancelled_runs {
            let mut other = runs.difference(&self.runs).copied().peekable();
            if other.peek().is_some() {
                unexplained.checks.push((*name).to_owned());
                unexplained_runs.extend(other);
            }
        }
        unexplained.workflow_runs = unexplained_runs.into_iter().collect();
        let unexplained = (!unexplained.checks.is_empty()).then(|| Box::new(unexplained));
        Some(CheckState::PreStartCancelled(Box::new(PreStartCancelled {
            checks: self.checks.into_iter().map(str::to_owned).collect(),
            workflow_runs: self.runs.into_iter().collect(),
            runner_shortage: Some(RunnerShortage {
                first_cancelled_ms,
                last_cancelled_ms,
                confirmed,
                jobs: jobs.to_vec(),
                checks_pending,
                failures: self.failures,
                unexplained,
            }),
        })))
    }
}

pub(super) fn timestamp_ms(value: &str) -> Option<u64> {
    let at = OffsetDateTime::parse(value, &Rfc3339).ok()?;
    u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CheckResult {
    Passed,
    PreStartCancelled,
    Pending,
    Unknown,
    Failed,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergedPull {
    head_ref_oid: Head,
    base_ref_name: String,
    state: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    merge_commit: Option<MergeCommit>,
}

#[derive(Deserialize)]
struct MergeCommit {
    oid: Head,
}

impl GraphReply {
    pub(crate) fn has_open_branch_pr(self) -> Result<bool, ForgeError> {
        if self.has_errors() {
            return Err(ForgeError::Incomplete);
        }
        self.0
            .pointer("/data/repository/pullRequests/totalCount")
            .and_then(Value::as_u64)
            .map(|count| count > 0)
            .ok_or(ForgeError::Incomplete)
    }

    /// The repository a query without errors returned.
    pub(crate) fn repository(mut self) -> Option<Value> {
        if self.has_errors() {
            return None;
        }
        self.0.pointer_mut("/data/repository").map(Value::take)
    }

    fn has_errors(&self) -> bool {
        self.0
            .get("errors")
            .is_some_and(|errors| !errors.as_array().is_some_and(Vec::is_empty))
    }

    fn errors(&self) -> impl Iterator<Item = &Value> {
        self.0["errors"].as_array().into_iter().flatten()
    }

    pub(crate) fn rate_limited(&self) -> bool {
        self.errors()
            .any(|error| error["type"].as_str() == Some("RATE_LIMITED"))
    }

    pub(crate) fn secondary_limited(&self) -> bool {
        std::iter::once(&self.0)
            .chain(self.errors())
            .filter_map(|entry| entry["message"].as_str())
            .any(|message| {
                message
                    .to_ascii_lowercase()
                    .contains("secondary rate limit")
            })
    }

    pub(crate) fn checks(
        mut self,
        head: &Head,
        base: &str,
        base_oid: &Head,
        named: bool,
    ) -> Result<Option<Checks>, ForgeError> {
        let Some(mut pull) = self.take_pull() else {
            return Ok(None);
        };
        let oid = |key: &str| {
            pull[key]
                .as_str()
                .and_then(|value| value.parse::<Head>().ok())
        };
        let branch = pull["baseRefName"].as_str();
        let state = pull["state"].as_str();
        let (graph_head, graph_base) = (oid("headRefOid"), oid("baseRefOid"));
        // Partial data can disprove REST identity even if the envelope is malformed.
        if branch.is_some_and(|value| value != base) {
            return Err(ForgeError::BaseChanged);
        }
        if state.is_some_and(|value| value != "OPEN")
            || graph_head.as_ref().is_some_and(|value| value != head)
            || graph_base.as_ref().is_some_and(|value| value != base_oid)
        {
            return Err(ForgeError::Incomplete);
        }
        if self.has_errors()
            || branch.is_none()
            || state.is_none()
            || graph_head.is_none()
            || graph_base.is_none()
        {
            return Ok(None);
        }
        // The query omits contexts only when its @include directive is false.
        if !named
            && let Some(rollup) = pull
                .get_mut("statusCheckRollup")
                .and_then(Value::as_object_mut)
        {
            rollup.entry("contexts").or_insert(Value::Null);
        }
        Ok(serde_json::from_value(pull).ok())
    }

    pub(crate) fn merge_commit(mut self, head: &Head, base: &str) -> Result<Head, ForgeError> {
        if self.has_errors() {
            return Err(ForgeError::GraphQlRejected);
        }
        let merged: MergedPull =
            serde_json::from_value(self.take_pull().ok_or(ForgeError::Incomplete)?)
                .map_err(|_| ForgeError::Incomplete)?;
        if merged.base_ref_name != base {
            return Err(ForgeError::BaseChanged);
        }
        if merged.head_ref_oid != *head || merged.state != "MERGED" {
            return Err(ForgeError::Incomplete);
        }
        merged
            .merge_commit
            .map(|commit| commit.oid)
            .ok_or(ForgeError::Incomplete)
    }

    fn take_pull(&mut self) -> Option<Value> {
        self.0
            .pointer_mut("/data/repository/pullRequest")
            .map(Value::take)
    }
}

impl Checks {
    fn contexts(&self) -> impl Iterator<Item = (usize, &NamedCheck, bool)> {
        let nodes = self
            .status_check_rollup
            .as_ref()
            .and_then(|rollup| rollup.contexts.as_ref())
            .map_or(&[][..], |contexts| &contexts.nodes);
        let any_required = nodes.iter().flatten().any(NamedCheck::is_required);
        nodes.iter().enumerate().filter_map(move |(index, check)| {
            let check = check.as_ref()?;
            Some((index, check, !any_required || check.is_required()))
        })
    }

    /// Failed workflow checks on this head, whether or not they gate the merge.
    pub(super) fn failed_checks(&self) -> Vec<FailedCheck> {
        self.contexts()
            .filter_map(|(index, check, gating)| {
                let (name, result) = check.result();
                (result == CheckResult::Failed).then_some(())?;
                Some(FailedCheck {
                    index,
                    name: name.to_owned(),
                    run: check.workflow_run()?,
                    started_ms: check.started_ms(),
                    gating,
                })
            })
            .collect()
    }

    /// Cancelled checks to confirm: those that gate the merge, and any other in
    /// a run whose gating check failed, since that check may only report on them.
    pub(super) fn runner_candidates(
        &self,
        repository: &crate::Repository,
        failed: &[FailedCheck],
    ) -> Vec<RunnerCandidate> {
        self.contexts()
            .filter_map(|(index, check, gating)| {
                let (run, job_id) = check.runner_candidate(repository)?;
                let wanted = gating || failed.iter().any(|check| check.gating && check.run == run);
                wanted.then(|| RunnerCandidate {
                    index,
                    name: check.result().0.to_owned(),
                    run,
                    job_id,
                    completed_ms: check.completed_ms(),
                })
            })
            .collect()
    }

    pub(super) fn set_runner_evidence(&mut self, index: usize, evidence: RunnerEvidence) {
        if let Some(check) = self
            .status_check_rollup
            .as_mut()
            .and_then(|rollup| rollup.contexts.as_mut())
            .and_then(|contexts| contexts.nodes.get_mut(index))
            .and_then(Option::as_mut)
        {
            check.set_runner_evidence(evidence);
        }
    }

    pub(crate) fn next_cursor(&self) -> Option<&str> {
        let page = &self
            .status_check_rollup
            .as_ref()?
            .contexts
            .as_ref()?
            .page_info;
        page.end_cursor
            .as_deref()
            .filter(|cursor| page.has_next_page && !cursor.is_empty())
    }

    pub(crate) fn append(&mut self, next: Self) -> bool {
        if self.is_draft != next.is_draft
            || self.mergeable != next.mergeable
            || self.merge_state_status != next.merge_state_status
            || self.review_decision != next.review_decision
        {
            return false;
        }
        let (Some(rollup), Some(more)) = (&mut self.status_check_rollup, next.status_check_rollup)
        else {
            return false;
        };
        if rollup.state != more.state {
            return false;
        }
        let (Some(contexts), Some(more)) = (&mut rollup.contexts, more.contexts) else {
            return false;
        };
        contexts.nodes.extend(more.nodes);
        contexts.page_info = more.page_info;
        true
    }

    fn required_state(&self, named: bool) -> CheckState {
        let Some(rollup) = &self.status_check_rollup else {
            return CheckState::Ready;
        };
        let Some(contexts) = &rollup.contexts else {
            return if named {
                CheckState::Unknown
            } else {
                CheckState::Ready
            };
        };
        let incomplete =
            contexts.page_info.has_next_page || contexts.nodes.iter().any(Option::is_none);
        let any_required = contexts.nodes.iter().flatten().any(NamedCheck::is_required);
        if !any_required && incomplete {
            return CheckState::Unknown;
        }
        let mut results = BTreeMap::new();
        let mut pre_start_runs: BTreeMap<&str, BTreeSet<WorkflowRunRef>> = BTreeMap::new();
        let mut shortages = Shortages::default();
        for check in contexts
            .nodes
            .iter()
            .flatten()
            .filter(|check| !any_required || check.is_required())
        {
            let (name, result) = check.result();
            if name.trim().is_empty() {
                return CheckState::Unknown;
            }
            if shortages.absorb(name, check) {
                continue;
            }
            if let Some(run) = check.pre_start_workflow_run() {
                pre_start_runs.entry(name).or_default().insert(run);
            }
            results
                .entry(name)
                .and_modify(|prior: &mut CheckResult| *prior = (*prior).max(result))
                .or_insert(result);
        }
        let has = |wanted| results.values().any(|result| *result == wanted);
        if has(CheckResult::Failed) {
            let failures = results
                .iter()
                .filter(|(_, result)| {
                    matches!(result, CheckResult::Failed | CheckResult::PreStartCancelled)
                })
                .map(|(name, _)| *name)
                .chain(shortages.unproven())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(str::to_owned)
                .collect();
            return CheckState::FailedRequired(failures);
        }
        if incomplete || has(CheckResult::Unknown) {
            return CheckState::Unknown;
        }
        let gating_pending = has(CheckResult::Pending);
        let run_pending = contexts.nodes.iter().flatten().any(|check| {
            check.workflow_run().is_some() && check.result().1 == CheckResult::Pending
        });
        if let Some(state) = shortages.state(
            run_pending || gating_pending,
            &self.starved,
            &pre_start_runs,
        ) {
            return state;
        }
        let cancelled_checks = results
            .iter()
            .filter(|(_, result)| **result == CheckResult::PreStartCancelled)
            .map(|(name, _)| (*name).to_owned())
            .collect::<Vec<_>>();
        if !cancelled_checks.is_empty() {
            if gating_pending {
                return CheckState::Pending;
            }
            return pre_start_cancelled_state(
                contexts,
                &results,
                &pre_start_runs,
                cancelled_checks,
            );
        }
        if gating_pending {
            return CheckState::Pending;
        }
        CheckState::Ready
    }

    pub(crate) fn state(&self, named: bool) -> CheckState {
        if self.is_draft {
            return CheckState::Blocked;
        }
        if self.mergeable == "CONFLICTING" || self.merge_state_status == "DIRTY" {
            return CheckState::Conflict;
        }
        let required = self.required_state(named);
        let review = self.review_decision.as_deref();
        let rollup = self.status_check_rollup.as_ref();
        let rollup_state = rollup.map(|rollup| rollup.state.as_str());
        if self.mergeable == "MERGEABLE" && self.merge_state_status == "BEHIND" {
            let only_base_moved = required == CheckState::Ready
                && matches!(review, None | Some("APPROVED"))
                && match rollup_state {
                    None | Some("SUCCESS") => true,
                    Some("PENDING" | "EXPECTED") => {
                        named && rollup.is_some_and(Rollup::pending_is_optional)
                    }
                    Some("ERROR" | "FAILURE") => {
                        named && rollup.is_some_and(Rollup::failure_is_optional)
                    }
                    _ => false,
                };
            return if only_base_moved {
                CheckState::BaseMoved
            } else {
                CheckState::BaseMovedWithUnreadyChecks
            };
        }
        if matches!(required, CheckState::FailedRequired(_)) {
            return required;
        }
        match (
            self.mergeable.as_str(),
            self.merge_state_status.as_str(),
            review,
            rollup_state,
        ) {
            (_, _, Some("CHANGES_REQUESTED" | "REVIEW_REQUIRED"), _) => CheckState::Blocked,
            _ if required != CheckState::Ready => required,
            (
                "MERGEABLE",
                "CLEAN" | "UNSTABLE",
                None | Some("APPROVED"),
                Some("PENDING" | "EXPECTED"),
            ) if named && rollup.is_some_and(Rollup::pending_is_optional) => CheckState::Ready,
            (_, _, _, Some("PENDING" | "EXPECTED")) => CheckState::Pending,
            ("MERGEABLE", "CLEAN", None | Some("APPROVED"), None | Some("SUCCESS")) => {
                CheckState::Ready
            }
            (
                "MERGEABLE",
                "CLEAN" | "UNSTABLE",
                None | Some("APPROVED"),
                Some("ERROR" | "FAILURE"),
            ) if named && rollup.is_some_and(Rollup::failure_is_optional) => CheckState::Ready,
            (_, _, _, Some("ERROR" | "FAILURE"))
            | (_, "BEHIND" | "BLOCKED" | "DRAFT" | "UNSTABLE", _, _) => CheckState::Blocked,
            _ => CheckState::Unknown,
        }
    }
}

fn pre_start_cancelled_state(
    contexts: &CheckContexts,
    results: &BTreeMap<&str, CheckResult>,
    pre_start_runs: &BTreeMap<&str, BTreeSet<WorkflowRunRef>>,
    cancelled_checks: Vec<String>,
) -> CheckState {
    let workflow_runs = results
        .iter()
        .filter(|(_, result)| **result == CheckResult::PreStartCancelled)
        .flat_map(|(name, _)| pre_start_runs.get(name).into_iter().flatten().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let pending_runs = contexts
        .nodes
        .iter()
        .flatten()
        .filter_map(|check| {
            let (_, result) = check.result();
            (result == CheckResult::Pending)
                .then(|| check.workflow_run().map(|run| run.run_id))
                .flatten()
        })
        .collect::<BTreeSet<_>>();
    if workflow_runs
        .iter()
        .any(|run| pending_runs.contains(&run.run_id))
    {
        return CheckState::Pending;
    }
    if workflow_runs.is_empty() {
        CheckState::FailedRequired(cancelled_checks)
    } else {
        CheckState::PreStartCancelled(Box::new(PreStartCancelled {
            checks: cancelled_checks,
            workflow_runs,
            runner_shortage: None,
        }))
    }
}
