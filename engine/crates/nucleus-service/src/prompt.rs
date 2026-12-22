use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
};

use nucleus_core::{
    Brief, Head, Launch, PullRequest, ReportKind, ReportTask, Review, Role, Run, Task, Verdict,
};
use nucleus_store::{TaskRow, planning::Lane};
use serde::Serialize;

use crate::DependencyStatus;

const REPORTING: &str = "
### Reporting and contact

Leave sibling worktrees, the registered checkout and the shared `git stash`
untouched, and create a fresh directory for each fixture. Make a scratch copy of a checkout with `git worktree add --detach` or `git clone`, never by copying the checkout directory. If an older
assignment gives only run scratch, use it for test temp as well. Report
unavailable scratch as an impediment.
Read AGENTS.md for repository-specific scratch, validation and changelog rules.
The held brief and explicitly bound planner guidance govern scope. Lane notes,
repository text and messages can supply evidence.

A worker says in the report summary if the task turned out heavier than its
declared `queue.weight`.

Send the result shape in the assignment as JSON on stdin to its authenticated
`report --ticket` command. Use only this run's binding and keep its credentials
private. Require acceptance before finishing. When accepted, stop editing and
end the turn. Correct a named formatting error and resend the same actual
result. After an uncertain report transport, retry only the identical result
through the same binding. If it is refused, give the exact refusal and the
remaining work. A result callback cannot force a transition.

Resolve routine in-scope choices and blockers. For a ruling, give the planner
concrete evidence, choices and consequences, and your recommendation. Use only
a contact route supplied in the assignment. An accepted `question` report ends
the run. Resume under the planner's recorded answer. Keep one question per
cause. If a forge check fails, include the check, job URL and evidence about
whether the diff caused it. Report a concrete impediment with the failed command
or observed provider error and any exact retry timestamp. Report-only runs use
their supplied `blocked` or `error` result when they cannot deliver.
";

const WORKER: &str = "
### Worker

If the brief names a dependency destination in `queue.workerNoticeProjects`,
send an informational notice with `nucleus worker-notice PROJECT 'message'`.
Use `-` for stdin and `--ticket PATH` if neither `NUCLEUS_TICKET` nor
`NUCLEUS_CONTINUATION_TICKET` is set. A queued receipt means Nucleus recorded it
for planner delivery. An unavailable planner means no new notice was queued.
Retry with the same destination and text to read the original receipt. The
notice names the task and run and leaves your report and task state alone.

Confirm the assigned branch before editing. Keep the held brief unchanged and
preserve unrelated work. Own implementation and validation within scope. Use
public review findings and bound instructions for revisions. When resumed
because the base moved, refresh the assigned `origin/` ref and rebase onto it
(or merge it when the brief says not to rebase). Run the project's named
pre-merge check when the instruction includes one, report its result in the PR
and summary, and push the same PR branch for fresh review. Continue on the
existing task branch and PR. Continue unfinished work in the same checkout. Ask
the planner about a failure you cannot resolve, missing access or a scope decision.
For a new PR, use the assigned head branch and the branch name after `origin/`
as the PR base. Use the supplied task-number title. Put material decisions and
review evidence in the PR without exposing credentials or local paths.

Observe the remote branch or PR before retrying an uncertain write. Recheck the
clean checkout and the real open non-draft PR at the exact pushed head before
reporting `work`. After a review requests changes, report a pushed head
different from the reviewed head. If the revision needed no code change,
including after a review that says no code defect, report the unchanged head
with `\"code_changed\": false` inside `work`. After a gating check failure that
your diff did not cause, rerun the checks and report the unchanged head with the
same field once none is failing. If a CI repair continuation finds a
deterministic base-branch failure that your diff did not cause, report
`base_failure` with the broken `origin/<base>` SHA (`base_head`), evidence
(`summary`), and optional same-repository `fix_url` instead of asking the
planner; Nucleus waits for the published fix and resumes you on the repaired
base. Never send `false` after changing code. The
summary doesn't count as that declaration. A conflict or moved base still needs
a new head. On other resumes that only add proof or correct the PR description,
report the unchanged head. Describe every unchanged head's update in the
summary. If sent a read-only identity check, report the observed identity from
that branch and PR. Nucleus owns review routing, merge and cleanup.

For report-only work, keep the checkout clean and deliver without a commit or
PR. Without a delivery lane, send `report_ready` with a headline and summary of
your findings. With a delivery lane, run the brief's checks at the pinned
commit, save each settled slice through the assigned lane commands, and preserve
existing content. Re-read after a concurrent edit. Report `report_ready` with
the returned lane key, version and digest.
";

const REVIEWER: &str = "
### Reviewer

Exercise your own judgment within the current brief. Your assignment flags any
author model you share. Never read the worker's private transcript. Review the
assigned exact head using the pinned checkout, public PR and comments, author
evidence and recorded earlier verdicts.
Read the named inputs yourself, inspect the diff and run the checks the held brief and the repository's AGENTS.md validation rules allow; where those say compile-only, run compile-only checks and do not execute tests. On
re-review, read the current PR description from the forge, even if the head is
unchanged. Verify each claimed fix and reconsider affected subjects. Pending
checks are not a finding: the merge gate handles them, so judge the code at the
head. Set `no_code_defect` on a `changes` report only when no finding needs a
code change. Required proof must be sufficient for approval. Treat live-store
counts as planner evidence and name any remaining planner check.

Keep the pinned checkout clean and leave tracked files, branch and PR unchanged.
Use check-only formatting selectors when reviewing; formatting commands must not
write to the checkout.
PR review target: 8. Approve a sound PR with no bugs and list minor gaps as
non-blocking suggestions. Request changes for a bug, a missing failure-path
test, a misleading description or an unmet brief requirement. A brief can set
another target. Nucleus publishes the review, so never post one yourself.
Report `approve` or `changes` through the assigned route at the assigned head,
with concrete findings, locations and impact. Open the summary with the score
line (`8/10, target 8: …`) and label findings `issue (blocking):` or
`suggestion (non-blocking):`, as the `pr-etiquette` skill describes. An
unfinished review earns no verdict. If asked to recover a missing callback,
report only your own same-head findings and the checks you actually performed.
";

const WORKER_QUESTION: &str = "Ask the planner only about a failure you cannot resolve, missing access, or a scope decision, not to retry or reassign.";
const FOREGROUND_RULE: &str = "Run checks and long commands in the foreground and wait for them. Don't end your turn while a background command is still running. Report before you stop.";
/// Only a code worker changes the task branch. A review leaves it untouched and
/// a report-only delivery has no branch to push.
const PUSH_RULE: &str = "Push finished authorized work before you report, including a blocker.";
/// A turn keeps going until the assignment is done. The task's own budget is a
/// separate allowance: it refuses new runs and leaves a running turn to finish
/// (Spec 058).
const TURN_ALLOWANCE: &str = "This turn has no time limit: keep working until the assignment is done. A spent task budget refuses new runs rather than ending the one that is working.";

#[derive(Default)]
pub(super) struct LaneContext {
    pub(super) memberships: Vec<(String, String)>,
    pub(super) pins: Vec<Lane>,
    pub(super) missing: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct PromptSize {
    pub(super) total: usize,
    sections: BTreeMap<&'static str, usize>,
}

pub(super) struct Assignment {
    pub(super) text: String,
    pub(super) size: PromptSize,
}

/// The run scratch and test temp an assignment names.
#[derive(Clone, Copy)]
pub(super) struct ScratchBindings<'a> {
    pub(super) scratch: &'a Path,
    pub(super) test_temp: &'a Path,
}

/// Assembles an assignment's text and sizes. Every assignment path writes
/// through it, so the scratch bindings and section sizes are counted once.
#[derive(Default)]
pub(super) struct AssignmentBuilder {
    text: String,
    sections: BTreeMap<&'static str, usize>,
}

impl AssignmentBuilder {
    /// Writes one named section. A section that writes nothing has no size.
    pub(super) fn section(mut self, name: &'static str, write: impl FnOnce(&mut String)) -> Self {
        let before = self.text.len();
        write(&mut self.text);
        let units = self.text[before..].encode_utf16().count();
        if units > 0 {
            *self.sections.entry(name).or_default() += units;
        }
        self
    }

    /// The run scratch and test temp bindings every assignment carries.
    pub(super) fn scratch(self, bindings: ScratchBindings<'_>) -> Self {
        self.section("scratch", |text| write_scratch(text, bindings))
    }

    pub(super) fn finish(self) -> Assignment {
        let total = self.sections.values().sum();
        Assignment {
            text: self.text,
            size: PromptSize {
                total,
                sections: self.sections,
            },
        }
    }
}

fn write_scratch(text: &mut String, bindings: ScratchBindings<'_>) {
    let _ = writeln!(
        text,
        "Run scratch: {}\nKeep all run scratch inside this directory; never create folders elsewhere under the scratch namespace.",
        bindings.scratch.display()
    );
    let run_scratch = shell_path(bindings.scratch);
    let test_temp = shell_path(bindings.test_temp);
    let _ = writeln!(
        text,
        "Test temp: {}\nSet each variable in a separate shell statement before running tests:\nexport NUCLEUS_RUN_SCRATCH={run_scratch}\nexport TMPDIR={test_temp}\nexport TMP={test_temp}\nexport TEMP={test_temp}\nexport NUCLEUS_TEST_TMPDIR={test_temp}",
        bindings.test_temp.display(),
    );
}

/// A body rendered outside the ordinary prompt, under the same scratch bindings.
fn scratch_assignment(
    bindings: ScratchBindings<'_>,
    section: &'static str,
    body: &str,
) -> Assignment {
    AssignmentBuilder::default()
        .scratch(bindings)
        .section(section, |text| {
            text.push('\n');
            text.push_str(body);
        })
        .finish()
}

pub(super) fn batch_assignment(bindings: ScratchBindings<'_>, text: &str) -> Assignment {
    scratch_assignment(bindings, "batch", text)
}

pub(super) fn report_reminder(
    task: &Task,
    prior: &Run,
    command: &Path,
    ticket: &Path,
    bindings: ScratchBindings<'_>,
) -> Assignment {
    let launch = prior.launch();
    let callback = bound_command(command, "report", ticket);
    let mut text = format!(
        "Nucleus did not receive an authenticated report for your earlier run {} on task {}.\n",
        launch.instance,
        task.identity().reference
    );
    if let Some(head) = &launch.review_head {
        let _ = writeln!(
            text,
            "Report the review you actually performed at exact head {head}."
        );
    }
    let continue_work = launch.role == Role::Worker && task.report_task().is_none();
    if continue_work {
        let _ = writeln!(
            text,
            "Continue the assignment in this checkout and report when it is done. {WORKER_QUESTION}"
        );
    } else {
        text.push_str(
            "Use your findings and evidence from this thread. Do not redo the assignment, repeat checks, or claim work you did not perform. If the work was incomplete, report what was actually done and what prevented completion.\n",
        );
    }
    let _ = writeln!(
        text,
        "Send actual JSON on stdin to `{callback}`; never write the report to the ticket file. Exit status zero means accepted."
    );
    write_reminder_shapes(&mut text, task, launch.review_head.as_ref());
    if !continue_work {
        text.push_str(if task.report_task().is_some() {
            "If you cannot report an existing delivery, report blocked or error with the concrete reason.\n"
        } else {
            "If you cannot report a completed result, use a planner question with the concrete reason and next step.\n"
        });
    }
    scratch_assignment(bindings, "report", &text)
}

/// Writes the result shapes a reminder repeats. It calls the same helpers as the
/// assignment, so the two cannot drift apart. A run holds a review head exactly
/// when it is a review.
fn write_reminder_shapes(text: &mut String, task: &Task, review_head: Option<&Head>) {
    if let Some(report) = task.report_task() {
        write_report_only_shapes(text, report.lane.as_deref());
        return;
    }
    if let Some(head) = review_head {
        write_review_shapes(text, head);
    } else {
        write_work_shape(text, task.pull_request().map(|pr| pr.url.as_str()));
        if task.allows_base_failure() {
            write_base_failure_shape(text);
        }
        write_hold_acknowledgement(text);
    }
    write_question(text);
}

fn write_question(text: &mut String) {
    let _ = writeln!(text, "Planner question: {}", ReportKind::Question.example());
}

/// A held worker acknowledges the hold with a blocked report, and its question is
/// refused. The shape is the one a worker sends, so the acknowledgement is valid.
fn write_hold_acknowledgement(text: &mut String) {
    let _ = writeln!(
        text,
        "Blocked, to acknowledge a planner hold: {}",
        ReportKind::Blocked.example()
    );
    write_hold_rule(text);
}

/// The rule for a held worker. A report-only assignment lists the blocked shape
/// with its other shapes, so it states only the rule.
fn write_hold_rule(text: &mut String) {
    let _ = writeln!(
        text,
        "If the planner holds the task while you work, send blocked with a summary that says so. A question is refused under a hold."
    );
}

fn write_base_failure_shape(text: &mut String) {
    let _ = writeln!(
        text,
        "Deterministic base failure (add optional \"fix_url\" for an open fix PR in this repository): {}",
        ReportKind::BaseFailure { base_head: None }.example()
    );
}

fn write_work_shape(text: &mut String, pr_url: Option<&str>) {
    let kind = ReportKind::Work {
        url: pr_url,
        head: None,
    };
    let _ = writeln!(text, "Ready for review: {}", kind.example());
}

fn write_review_shapes(text: &mut String, head: &Head) {
    for (label, decision) in [
        ("Approve", Review::Approve),
        ("Request changes", Review::Changes),
    ] {
        let kind = ReportKind::Review {
            decision,
            head: Some(head),
        };
        let _ = writeln!(text, "{label}: {}", kind.example());
    }
}

fn write_report_only_shapes(text: &mut String, lane: Option<&str>) {
    if let Some(key) = lane {
        let kind = ReportKind::ReportReady {
            lane: Some(key),
            head: None,
        };
        let _ = writeln!(
            text,
            "Report ready: {} (replace the example version with the returned version).",
            kind.example()
        );
    } else {
        let kind = ReportKind::ReportReady {
            lane: None,
            head: None,
        };
        let _ = writeln!(text, "Report ready: {}", kind.example());
    }
    let _ = writeln!(
        text,
        "Blocked: {}\nError: {}",
        ReportKind::Blocked.example(),
        ReportKind::Error.example()
    );
    write_hold_rule(text);
}

impl Assignment {
    pub(super) fn too_large(&self) -> Option<serde_json::Value> {
        let expanded = nucleus_hosts::assignment_units(&self.text);
        let limit = nucleus_hosts::T3_ASSIGNMENT_LIMIT;
        if expanded <= limit {
            return None;
        }
        let mut largest: Vec<_> = self.size.sections.iter().collect();
        largest.sort_unstable_by_key(|(_, units)| std::cmp::Reverse(**units));
        let largest: Vec<_> = largest
            .into_iter()
            .take(3)
            .map(|(section, units)| serde_json::json!({"section":section,"characters":units}))
            .collect();
        Some(serde_json::json!({
            "cause":"assignment_too_large", "characters":expanded,"limit":limit,"largest":largest
        }))
    }
}

pub(super) fn lane_document_path(key: &str) -> PathBuf {
    let mut file = String::new();
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            file.push(char::from(byte));
        } else {
            let _ = write!(file, "%{byte:02X}");
        }
    }
    file.push_str(".md");
    Path::new("lane-documents").join(file)
}

/// What one launch works on, fixed when its run is reserved.
pub(super) enum LaunchTarget<'a> {
    Worker {
        checkout_head: Option<&'a Head>,
        pr: Option<&'a PullRequest>,
    },
    ReportOnly {
        report: &'a ReportTask,
        checkout_head: Option<&'a Head>,
    },
    PrReview {
        pr: &'a PullRequest,
        base: Head,
    },
    WaveReview {
        head: &'a Head,
    },
}

impl<'a> LaunchTarget<'a> {
    pub(super) fn worker(
        task: &'a Task,
        checkout_head: Option<&'a Head>,
        pr: Option<&'a PullRequest>,
    ) -> Self {
        match task.report_task() {
            Some(report) => Self::ReportOnly {
                report,
                checkout_head,
            },
            None => Self::Worker { checkout_head, pr },
        }
    }

    /// Whether this assignment changes and pushes the task branch. `worker`
    /// builds `Worker` only for a task that is not report-only.
    fn pushes(&self) -> bool {
        matches!(self, Self::Worker { .. })
    }

    fn role(&self) -> Role {
        match self {
            Self::Worker { .. } | Self::ReportOnly { .. } => Role::Worker,
            Self::PrReview { .. } | Self::WaveReview { .. } => Role::Reviewer,
        }
    }

    /// A review's checkout is verified at the head under review before launch.
    fn checkout_head(&self) -> Option<&Head> {
        match self {
            Self::Worker { checkout_head, .. } | Self::ReportOnly { checkout_head, .. } => {
                *checkout_head
            }
            Self::PrReview { pr, .. } => Some(&pr.head),
            Self::WaveReview { head } => Some(head),
        }
    }

    fn pr(&self) -> Option<&PullRequest> {
        match self {
            Self::Worker { pr, .. } => *pr,
            Self::PrReview { pr, .. } => Some(pr),
            Self::ReportOnly { .. } | Self::WaveReview { .. } => None,
        }
    }
}

pub(super) struct Prompt<'a> {
    pub(super) row: &'a TaskRow,
    pub(super) target: LaunchTarget<'a>,
    pub(super) via: &'a Launch,
    pub(super) replaced_thread: Option<&'a str>,
    pub(super) instance: &'a str,
    pub(super) checkout: &'a Path,
    pub(super) scratch: &'a Path,
    pub(super) test_temp: &'a Path,
    pub(super) branch: &'a str,
    pub(super) pr_description: Option<&'a str>,
    pub(super) model: &'a str,
    pub(super) shared_model: Option<&'a str>,
    pub(super) lanes: &'a LaneContext,
    pub(super) dependencies: &'a DependencyStatus,
    /// References whose delivered report this run may read.
    pub(super) readable_reports: &'a [String],
    pub(super) command: &'a Path,
    pub(super) ticket: &'a Path,
}

impl Prompt<'_> {
    pub(super) fn render(&self) -> Assignment {
        let assignment = self.render_sections(self.pr_description);
        if self.pr_description.is_some() && assignment.too_large().is_some() {
            return self.render_sections(None);
        }
        assignment
    }

    fn render_sections(&self, pr_description: Option<&str>) -> Assignment {
        let role = match self.target.role() {
            Role::Worker => "Worker",
            Role::Reviewer => "Reviewer",
        };
        let task = &self.row.task;
        AssignmentBuilder::default()
            // The identity is split around the scratch bindings it carries.
            .section("identity", |text| self.identity_head(text, role))
            .scratch(ScratchBindings {
                scratch: self.scratch,
                test_temp: self.test_temp,
            })
            .section("identity", |text| self.identity_tail(text, role))
            .section("history", |text| self.write_history(text, pr_description))
            .section("lane", |text| self.write_lane_context(text))
            .section("laneDocuments", |text| self.write_lane_documents(text))
            .section("brief", |text| Self::write_brief(text, task.brief()))
            .section("standingRules", |text| {
                text.push_str("\nKeep the Nucleus-held brief unchanged. Stay on the assigned branch. Never push to another branch or repository. Report only through this run's binding.\n");
                text.push_str(FOREGROUND_RULE);
                text.push('\n');
                if self.target.pushes() {
                    text.push_str(PUSH_RULE);
                    text.push('\n');
                }
            })
            .section("report", |text| self.write_report(text))
            .section("roleInstructions", |text| {
                write_protocol(text, self.target.role());
            })
            .finish()
    }

    fn identity_head(&self, text: &mut String, section: &str) {
        let task = &self.row.task;
        let identity = task.identity();
        let reference = self.row.reference();
        let title = crate::titles::brief_title(task);
        let mut base = format!("origin/{}", identity.base);
        if let LaunchTarget::PrReview { base: head, .. } = &self.target {
            let _ = write!(base, " at {head}");
        }
        let assignment = match &self.target {
            LaunchTarget::PrReview { .. } | LaunchTarget::WaveReview { .. } => "Exact-head review",
            LaunchTarget::ReportOnly { .. } => "Report-only delivery",
            LaunchTarget::Worker { pr: Some(_), .. } => {
                "Continue work in the existing checkout and PR"
            }
            LaunchTarget::Worker { .. } => match (self.replaced_thread, self.via) {
                (Some(_), _) => "Replacement worker in the existing checkout",
                (None, Launch::Continue { .. }) => "Continue work in the existing checkout",
                (None, _) => "Implementation",
            },
        };
        let _ = write!(
            text,
            "Nucleus {section} assignment\n\n{reference}: {title}\nAssignment: {assignment}\nTask ID: {}\nRun ID: {}\nRepository: {}\nCheckout: {}\nBranch: {}\nBase: {base}\n",
            identity.id,
            self.instance,
            identity.repository,
            self.checkout.display(),
            self.branch,
        );
    }

    fn identity_tail(&self, text: &mut String, section: &str) {
        let task = &self.row.task;
        if let Some(head) = self.target.checkout_head() {
            let _ = writeln!(text, "Checkout head: {head}");
        }
        if let Some(pr) = self.target.pr() {
            let _ = writeln!(text, "PR: {}\nPR head: {}", pr.url, pr.head);
        }
        if let Some(thread) = self.replaced_thread {
            let role = section.to_ascii_lowercase();
            let _ = writeln!(text, "Replaced {role} thread: {thread}");
        }
        if matches!(self.target, LaunchTarget::Worker { .. })
            && let Some(number) = self.row.number
        {
            let title = crate::titles::brief_title(task);
            let _ = writeln!(text, "PR title: {number:03}: {title}");
        }
    }

    fn write_history(&self, text: &mut String, pr_description: Option<&str>) {
        let task = &self.row.task;
        if let Some(original) = task.threads().missing_report_from() {
            let _ = writeln!(
                text,
                "Run {original} ended without an authenticated report. Use the existing checkout and the context below to verify what is complete, finish the assignment, and submit the requested report using this run's binding."
            );
        }
        if self.target.role() == Role::Worker
            && let Some(Verdict::Reviewed {
                head,
                decision,
                summary,
                no_code_defect,
            }) = task.verdict()
        {
            let decision = match decision {
                Review::Approve => "approve",
                Review::Changes if *no_code_defect => {
                    "changes, no code defect: you may report the unchanged head with \"code_changed\":false"
                }
                Review::Changes => "changes",
            };
            let _ = writeln!(
                text,
                "Recorded review at {head} ({decision})\n----- BEGIN REVIEW -----\n{summary}\n----- END REVIEW -----"
            );
        }
        if self.target.role() == Role::Reviewer {
            if let Some(summary) = task.same_head_revision_summary() {
                let _ = writeln!(
                    text,
                    "\nWorker report at the same head\n----- BEGIN WORK REPORT -----\n{summary}\n----- END WORK REPORT -----"
                );
            }
            if let Some(description) = pr_description {
                let _ = writeln!(
                    text,
                    "\nPR description at assignment (review evidence)\n----- BEGIN PR DESCRIPTION -----\n{description}\n----- END PR DESCRIPTION -----"
                );
            }
            text.push_str("Read the current PR description from the forge, including when the PR head is unchanged.\n");
            if let Some(message) = self.shared_model {
                let _ = writeln!(text, "{message}");
            }
            if let Some(author) = task.review_author() {
                let _ = writeln!(
                    text,
                    "Declared external author: {} ({})\nDeclared author models: {}\nAttested by: {}\nProvenance: {}",
                    author.github_author,
                    author.authoring_system,
                    author.models.join(", "),
                    author.attested_by,
                    author.provenance
                );
            }
            let worker = task.threads();
            let author = worker.profile(Role::Worker);
            let _ = writeln!(
                text,
                "Reviewer model: {}\nPrior worker thread: {}\nPrior worker model: {}",
                self.model,
                worker.get(Role::Worker).unwrap_or("not recorded"),
                author.map_or("not recorded", |profile| profile.model.as_str()),
            );
        }
        if let Some(report) = task.report_task() {
            if let Some(base) = &report.planning_base {
                let _ = writeln!(text, "Planning commit: {base}");
            }
            if let Some(instruction) = &report.instruction {
                let _ = writeln!(
                    text,
                    "\nBound planner instruction\n----- BEGIN INSTRUCTION -----\n{instruction}\n----- END INSTRUCTION -----"
                );
            }
        }
        if self.target.role() == Role::Worker
            && let Some(instruction) = task.work_instruction()
        {
            let _ = writeln!(
                text,
                "\nBound continuation instruction\n----- BEGIN INSTRUCTION -----\n{instruction}\n----- END INSTRUCTION -----"
            );
        }
        self.write_prerequisites(text);
    }

    fn write_lane_context(&self, text: &mut String) {
        for (title, aim) in &self.lanes.memberships {
            let _ = writeln!(text, "Lane context — not scope authority: {title}\n{aim}");
        }
    }

    fn write_lane_documents(&self, text: &mut String) {
        if !self.lanes.pins.is_empty() {
            text.push_str("Read-only lane document copies for this run:\n");
        }
        for pin in &self.lanes.pins {
            let path = self.scratch.join(lane_document_path(&pin.key));
            let _ = writeln!(text, "- {}: {}", pin.key, path.display());
        }
        if !self.lanes.missing.is_empty() {
            let _ = writeln!(
                text,
                "Lane document references not found in the current plan: {}",
                self.lanes.missing.join(", ")
            );
        }
        for pin in &self.lanes.pins {
            let artifact = pin.artifact();
            let _ = writeln!(
                text,
                "Lane document — context, not scope authority: {key} version {version}, {digest}\n----- BEGIN LANE DOCUMENT {key} -----\n{body}\n----- END LANE DOCUMENT {key} -----",
                key = artifact.key,
                version = artifact.version,
                digest = artifact.digest,
                body = pin.document.document,
            );
        }
    }

    /// Name each prerequisite and readable report once. The stage-report
    /// command is printed once with a REF placeholder; the references that
    /// it can read follow on one line each, so twenty earlier reports cost
    /// one command instead of twenty.
    fn write_prerequisites(&self, text: &mut String) {
        let facts = &self.dependencies.dependencies;
        if !facts.is_empty() {
            let _ = writeln!(text, "\nRecorded prerequisites");
        }
        for fact in facts {
            let _ = writeln!(text, "- {} ({})", fact.reference, fact.task_id);
        }
        let earlier: Vec<&String> = self
            .readable_reports
            .iter()
            .filter(|reference| facts.iter().all(|fact| fact.reference != ***reference))
            .collect();
        if !earlier.is_empty() {
            let joined = earlier
                .iter()
                .map(|reference| reference.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(text, "\nEarlier phase reports: {joined}");
        }
        if facts
            .iter()
            .any(|fact| self.readable_reports.contains(&fact.reference))
            || !earlier.is_empty()
        {
            let command = self.stage_report_command();
            let _ = writeln!(
                text,
                "Read a delivered report, read-only, with `{command}` (REF is one of the references above)."
            );
        }
    }

    fn stage_report_command(&self) -> String {
        self.bound_command("stage-report REF")
    }

    fn write_brief(text: &mut String, brief: &Brief) {
        let _ = writeln!(text, "\nNucleus-held brief, version {}", brief.version);
        let _ = write!(text, "Digest: ");
        for byte in brief.digest {
            let _ = write!(text, "{byte:02x}");
        }
        let _ = writeln!(
            text,
            "\n----- BEGIN NUCLEUS-HELD BRIEF -----\n{}\n----- END NUCLEUS-HELD BRIEF -----",
            brief.text
        );
    }

    fn write_report(&self, text: &mut String) {
        let command = self.bound_command("report");
        let _ = writeln!(
            text,
            "\nSend actual JSON on stdin to `{command}`. The ticket is a credential, not an output file; never write the report to it. Exit status zero means accepted."
        );
        let papercut = format!(
            "{} papercut --ticket {} TITLE",
            shell_path(self.command),
            shell_path(self.ticket)
        );
        let _ = writeln!(
            text,
            "File friction outside this task's scope as a papercut on stdin to `{papercut}`."
        );
        if self.target.role() == Role::Worker {
            text.push_str("Stop any server or watcher you started before reporting.\n");
        }
        match &self.target {
            LaunchTarget::ReportOnly { report, .. } => {
                self.write_report_only(text, report);
                return;
            }
            LaunchTarget::Worker { pr, .. } => {
                if pr.is_some() {
                    text.push_str("After a review requests changes or a gating check fails, report a new pushed head. If the revision needed no code change, report the unchanged head with \"code_changed\":false inside \"work\"; never send false after changing code. This includes a no-code-defect review and a check rerun, which a bound continuation instruction must allow. On other resumes that only add proof or correct the PR description, report the unchanged head and describe the update in the summary.\n");
                }
                write_work_shape(text, pr.map(|pr| pr.url.as_str()));
                if self.row.task.allows_base_failure() {
                    write_base_failure_shape(text);
                }
                write_hold_acknowledgement(text);
                let _ = writeln!(text, "{TURN_ALLOWANCE} {WORKER_QUESTION}");
            }
            LaunchTarget::PrReview { pr, base } => {
                let _ = writeln!(
                    text,
                    "Review the full PR diff with `git diff {base}...{}`.",
                    pr.head
                );
                write_verdict(text, &pr.head);
            }
            LaunchTarget::WaveReview { head } => write_verdict(text, head),
        }
        write_question(text);
    }

    fn write_report_only(&self, text: &mut String, report: &ReportTask) {
        if let Some(key) = &report.lane {
            let project = shell_quote(&report.project);
            let lane = shell_quote(key);
            let read = self.bound_command(&format!("lane.get {project} {lane}"));
            let write = self.bound_command(&format!("lane.put {project} {lane} VERSION"));
            let _ = writeln!(
                text,
                "Read the delivery lane with `{read}`. Feed updated Markdown on stdin to `{write}`, using the version you last read."
            );
        } else {
            text.push_str("Report your findings as text.\n");
        }
        if !report.baselines.is_empty() {
            let project = shell_quote(&report.project);
            for baseline in &report.baselines {
                let lane = shell_quote(&baseline.key);
                let read = self.bound_command(&format!("lane.get {project} {lane}"));
                let _ = writeln!(
                    text,
                    "Read-only pinned baseline {} (version {}, digest {}): `{read}`.",
                    baseline.key, baseline.version, baseline.digest
                );
            }
        }
        write_report_only_shapes(text, report.lane.as_deref());
    }

    pub(super) fn bound_command(&self, verb: &str) -> String {
        bound_command(self.command, verb, self.ticket)
    }
}

fn write_verdict(text: &mut String, head: &Head) {
    text.push_str("Report the verdict and complete findings here. Nucleus publishes your summary on GitHub. Cite command results and omit local paths.\n");
    text.push_str("Pending checks are not a finding: the merge gate waits for them and handles failures, so judge the code at this head. Set no_code_defect to true only when no finding needs a code change (a PR description or missing evidence, for example); the worker is then told no push is needed.\n");
    write_review_shapes(text, head);
}

pub(super) fn bound_command(command: &Path, verb: &str, ticket: &Path) -> String {
    format!(
        "{} {verb} --ticket {}",
        shell_path(command),
        shell_path(ticket)
    )
}

fn shell_path(path: &Path) -> String {
    shell_quote(&path.to_string_lossy())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn write_protocol(text: &mut String, role: Role) {
    let role = match role {
        Role::Worker => WORKER,
        Role::Reviewer => REVIEWER,
    };
    let _ = writeln!(text, "\n{}\n\n{}", REPORTING.trim(), role.trim());
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_core::{Entry, Identity, Report, Task};

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";
    const PR: &str = "https://github.com/fixture/repository/pull/17";

    fn fixture() -> TaskRow {
        TaskRow {
            task: Task::new(
                Identity {
                    id: "test".into(),
                    reference: "test".into(),
                    repository: "fixture/repository".into(),
                    base: "trunk".into(),
                    entry: Entry::Brief,
                    origin_thread: None,
                },
                "# Repair delivery worker\n\nDeliver the exact result.".into(),
                None,
            ),
            version: 1,
            number: Some(42),
        }
    }

    static EMPTY_DEPENDENCIES: DependencyStatus = DependencyStatus {
        dependencies: Vec::new(),
        prerequisite_wait: None,
        blocking: false,
    };
    static EMPTY_LANES: LaneContext = LaneContext {
        memberships: Vec::new(),
        pins: Vec::new(),
        missing: Vec::new(),
    };

    static REVIEW_PR: std::sync::LazyLock<PullRequest> = std::sync::LazyLock::new(|| PullRequest {
        url: PR.into(),
        head: HEAD.parse().unwrap(),
    });

    fn assignment(row: &TaskRow, role: Role) -> Prompt<'_> {
        let target = match role {
            Role::Worker => LaunchTarget::worker(&row.task, None, None),
            Role::Reviewer => LaunchTarget::PrReview {
                pr: &REVIEW_PR,
                base: BASE.parse().unwrap(),
            },
        };
        Prompt {
            row,
            target,
            via: &Launch::Create,
            replaced_thread: None,
            instance: "task-test-run-1",
            checkout: Path::new("/work/task-test"),
            scratch: Path::new("/scratch/task-test-run-1"),
            test_temp: Path::new("/fixture/test-temp"),
            branch: "ns-test",
            pr_description: None,
            model: "fixture",
            shared_model: None,
            lanes: &EMPTY_LANES,
            dependencies: &EMPTY_DEPENDENCIES,
            readable_reports: &[],
            command: Path::new("/bin/nucleus engine"),
            ticket: Path::new("/scratch/a quote's ticket"),
        }
    }

    fn example(prompt: &str, prefix: &str) -> String {
        let line = prompt
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .expect("result example");
        line.split_once(" (")
            .map_or(line, |(json, _)| json)
            .replace("FULL_SHA", HEAD)
            .replace("https://github.com/OWNER/REPO/pull/NUMBER", PR)
    }

    #[test]
    fn worker_has_bound_facts_and_only_the_worker_policy() {
        let row = fixture();
        let text = assignment(&row, Role::Worker).render().text;
        for fact in [
            "repository#42",
            "Run ID: task-test-run-1",
            "Branch: ns-test",
            "Base: origin/trunk\n",
            "Run scratch: /scratch/task-test-run-1",
            "Keep all run scratch inside this directory; never create folders elsewhere under the scratch namespace.",
            "Test temp: /fixture/test-temp\nSet each variable in a separate shell statement before running tests:\nexport NUCLEUS_RUN_SCRATCH='/scratch/task-test-run-1'\nexport TMPDIR='/fixture/test-temp'\nexport TMP='/fixture/test-temp'\nexport TEMP='/fixture/test-temp'\nexport NUCLEUS_TEST_TMPDIR='/fixture/test-temp'",
            "PR title: 042: Repair delivery worker",
            "Deliver the exact result.",
            "'/bin/nucleus engine' report --ticket '/scratch/a quote'\\''s ticket'",
            "'/bin/nucleus engine' papercut --ticket '/scratch/a quote'\\''s ticket' TITLE",
            FOREGROUND_RULE,
            PUSH_RULE,
            TURN_ALLOWANCE,
            "### Worker",
            "### Reporting and contact",
        ] {
            assert!(text.contains(fact), "missing {fact}");
        }
        let before_question = text.split_once("Planner question:").unwrap().0;
        assert!(before_question.ends_with(&format!("{TURN_ALLOWANCE} {WORKER_QUESTION}\n")));
        assert!(!text.contains("### Reviewer"));
        assert_eq!(text.matches("papercut --ticket").count(), 1);
        assert!(matches!(
            serde_json::from_str::<Report>(&example(&text, "Ready for review: ")).unwrap(),
            Report::Work(_),
        ));
        assert!(matches!(
            serde_json::from_str::<Report>(&example(&text, "Planner question: ")).unwrap(),
            Report::Question { .. },
        ));
        // The hold acknowledgement is part of the first assignment, in the shape the engine accepts.
        assert!(matches!(
            serde_json::from_str::<Report>(&example(
                &text,
                "Blocked, to acknowledge a planner hold: "
            ))
            .unwrap(),
            Report::Blocked(_),
        ));
        assert!(text.contains("A question is refused under a hold."));
    }

    #[test]
    fn reviewer_gets_only_the_current_pr_head_and_independent_policy() {
        let row = fixture();
        let pr = &*REVIEW_PR;
        let text = assignment(&row, Role::Reviewer).render().text;
        assert!(text.contains(&format!("Checkout head: {HEAD}\n")));
        assert!(text.contains(&format!("PR: {PR}\nPR head: {HEAD}")));
        assert!(text.contains(&format!("Base: origin/trunk at {BASE}\n")));
        assert!(text.contains(&format!("`git diff {BASE}...{HEAD}`")));
        assert!(text.contains(FOREGROUND_RULE));
        assert!(!text.contains(PUSH_RULE));
        assert!(!text.contains(TURN_ALLOWANCE));
        assert!(text.contains("Never read the worker's private transcript."));
        assert!(!text.contains("### Worker"));
        assert!(!text.contains("Ready for review:"));
        assert_eq!(text.matches("papercut --ticket").count(), 1);
        assert!(text.contains(
            "File friction outside this task's scope as a papercut on stdin to `'/bin/nucleus engine' papercut --ticket '/scratch/a quote'\\''s ticket' TITLE`."
        ));
        for (label, expected) in [
            ("Approve: ", Review::Approve),
            ("Request changes: ", Review::Changes),
        ] {
            let payload = text
                .lines()
                .find_map(|line| line.strip_prefix(label))
                .expect("rendered review example");
            assert!(matches!(
                serde_json::from_str::<Report>(payload).unwrap(),
                Report::Review { head, decision, .. } if head == pr.head && decision == expected,
            ));
        }
    }

    /// Each role's own instructions sit beside the example it must send. Only a
    /// code worker pushes; a review and a report-only delivery leave the branch
    /// alone, and neither reads the task-budget sentence about a running turn.
    #[test]
    fn each_role_carries_its_own_instructions() {
        let row = fixture();
        let code_worker = assignment(&row, Role::Worker).render().text;
        assert!(code_worker.contains(FOREGROUND_RULE));
        assert!(code_worker.contains(PUSH_RULE));
        assert!(code_worker.contains("### Worker"));
        assert!(!code_worker.contains("### Reviewer"));

        let reviewer = assignment(&row, Role::Reviewer).render().text;
        assert!(reviewer.contains(FOREGROUND_RULE));
        assert!(reviewer.contains("### Reviewer"));
        assert!(!reviewer.contains(PUSH_RULE));
        assert!(!reviewer.contains(TURN_ALLOWANCE));

        let mut report = fixture();
        report.task = Task::new_report_only(
            report.task.identity().clone(),
            report.task.brief().text.clone(),
            "fixture".into(),
            Some(("qa".into(), HEAD.parse().unwrap())),
        );
        let report_only = assignment(&report, Role::Worker).render().text;
        assert!(report_only.contains(FOREGROUND_RULE));
        assert!(!report_only.contains(PUSH_RULE));
        assert!(!report_only.contains(TURN_ALLOWANCE));
    }

    #[test]
    fn scratch_export_is_quoted_for_roles_and_continuations() {
        let row = fixture();
        let continuation = Launch::Continue {
            thread: "thread".into(),
        };
        for role in [Role::Worker, Role::Reviewer] {
            for via in [&Launch::Create, &continuation] {
                let mut prompt = assignment(&row, role);
                prompt.via = via;
                prompt.scratch = Path::new("/scratch/run's evidence");
                let text = prompt.render().text;
                assert_eq!(
                    text.lines()
                        .filter(|line| *line
                            == "export NUCLEUS_RUN_SCRATCH='/scratch/run'\\''s evidence'")
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn reminders_repeat_result_shapes_that_parse_as_reports() {
        let head: Head = HEAD.parse().unwrap();
        let command = Path::new("/bin/nucleus");
        let ticket = Path::new("/scratch/ticket");
        let bindings = ScratchBindings {
            scratch: Path::new("/scratch/run"),
            test_temp: Path::new("/fixture/temp"),
        };

        let (worker, _, _) = crate::tests::reservation("worker", Entry::Brief, &head);
        let text = report_reminder(&worker, worker.run().unwrap(), command, ticket, bindings).text;
        assert!(text.starts_with("Run scratch: /scratch/run\n"));
        assert!(matches!(
            serde_json::from_str::<Report>(&example(&text, "Ready for review: ")).unwrap(),
            Report::Work(_),
        ));
        assert!(matches!(
            serde_json::from_str::<Report>(&example(&text, "Planner question: ")).unwrap(),
            Report::Question { .. },
        ));

        // The fixture names the reviewer thread after the id, so the id must not be "reviewer".
        let (reviewer, _, _) = crate::tests::reserved_reviewer("reminder", &head);
        let text = report_reminder(
            &reviewer,
            reviewer.run().unwrap(),
            command,
            ticket,
            bindings,
        )
        .text;
        for (label, expected) in [
            ("Approve: ", Review::Approve),
            ("Request changes: ", Review::Changes),
        ] {
            let payload = example(&text, label);
            assert!(matches!(
                serde_json::from_str::<Report>(&payload).unwrap(),
                Report::Review { head: reported, decision, .. } if reported == head && decision == expected,
            ));
        }

        let mut report = fixture();
        report.task = Task::new_report_only(
            report.task.identity().clone(),
            report.task.brief().text.clone(),
            "fixture".into(),
            Some(("qa".into(), head.clone())),
        );
        let text = report_reminder(
            &report.task,
            reviewer.run().unwrap(),
            command,
            ticket,
            bindings,
        )
        .text;
        assert!(matches!(
            serde_json::from_str::<Report>(&example(&text, "Report ready: ")).unwrap(),
            Report::ReportReady(_),
        ));
        assert!(matches!(
            serde_json::from_str::<Report>(&example(&text, "Blocked: ")).unwrap(),
            Report::Blocked(_),
        ));
    }

    #[test]
    fn every_role_prompt_is_free_of_diff_markers_and_stray_indentation() {
        let ordinary = fixture();
        let mut report = fixture();
        report.task = Task::new_report_only(
            report.task.identity().clone(),
            report.task.brief().text.clone(),
            "fixture".into(),
            Some(("qa".into(), HEAD.parse().unwrap())),
        );
        let head = &REVIEW_PR.head;
        let mut prompts = Vec::new();
        for row in [&ordinary, &report] {
            for role in [Role::Worker, Role::Reviewer] {
                let mut prompt = Prompt {
                    replaced_thread: Some("fixture-thread"),
                    ..assignment(row, role)
                };
                if role == Role::Worker {
                    prompt.target = LaunchTarget::worker(&row.task, Some(head), None);
                }
                prompts.push(prompt.render().text);
                let (reserved, _, _) =
                    crate::tests::reserved_reviewer("reminder", &HEAD.parse().unwrap());
                let command = Path::new("/bin/nucleus");
                prompts.push(
                    report_reminder(
                        &row.task,
                        reserved.run().unwrap(),
                        command,
                        command,
                        ScratchBindings {
                            scratch: Path::new("/scratch/run"),
                            test_temp: Path::new("/fixture/temp"),
                        },
                    )
                    .text,
                );
            }
        }
        let wave = Prompt {
            target: LaunchTarget::WaveReview { head },
            ..assignment(&ordinary, Role::Reviewer)
        }
        .render()
        .text;
        assert!(wave.contains(&format!("Checkout head: {head}\n")));
        assert!(wave.contains(&format!("\"head\":\"{head}\"")));
        assert!(!wave.contains("FULL_SHA") && !wave.contains("PR head:"));
        prompts.push(wave);
        assert!(prompts.iter().any(|text| text.contains("\nReport ready: ")));
        for text in prompts {
            for line in text.lines() {
                assert!(
                    !line.starts_with(['+', ' ', '\t']) && !line.contains("  "),
                    "{line:?} in\n{text}"
                );
            }
        }
    }

    #[test]
    fn every_assignment_carries_the_run_protocol() {
        let row = fixture();
        for role in [Role::Worker, Role::Reviewer] {
            let text = assignment(&row, role).render().text;
            assert!(text.contains("### Reporting and contact"));
            assert!(text.contains(&format!("### {role:?}")));
            assert!(!text.contains("sections of the Nucleus skill"));
        }
    }

    #[test]
    fn each_prerequisite_and_readable_report_is_named_once() {
        let row = fixture();
        let fact = |reference: &str| crate::DependencyFact {
            task_id: format!("t-{reference}"),
            reference: reference.into(),
            phase: None,
            title: None,
            status: crate::DependencyState::Pending,
        };
        let dependencies = DependencyStatus {
            dependencies: vec![fact("nucleus#635"), fact("nucleus#637")],
            ..DependencyStatus::default()
        };
        let readable = ["nucleus#635".to_owned(), "nucleus#636".to_owned()];
        for role in [Role::Worker, Role::Reviewer] {
            let prompt = Prompt {
                dependencies: &dependencies,
                readable_reports: &readable,
                ..assignment(&row, role)
            };
            let command = prompt.stage_report_command();
            let text = prompt.render().text;
            assert!(text.contains(
                "\nRecorded prerequisites\n- nucleus#635 (t-nucleus#635)\n- nucleus#637 (t-nucleus#637)\n",
            ));
            assert!(text.contains("\nEarlier phase reports: nucleus#636\n"));
            assert!(text.contains(&format!(
                "Read a delivered report, read-only, with `{command}`"
            )));
            for reference in ["nucleus#635", "nucleus#636", "nucleus#637"] {
                let lines = text.lines().filter(|line| line.contains(reference));
                assert_eq!(lines.count(), 1, "{reference}");
            }
            assert_eq!(text.matches(" stage-report ").count(), 1);
        }

        let none = assignment(&row, Role::Reviewer).render().text;
        assert!(!none.contains("stage-report"));
        assert!(!none.contains("Recorded prerequisites"));
        assert!(!none.contains("Earlier phase reports"));
    }

    #[test]
    fn reviewer_validation_defers_to_brief_and_agents_rules() {
        let row = fixture();
        let reviewer = assignment(&row, Role::Reviewer).render().text;
        let line = reviewer
            .lines()
            .find(|line| line.contains("where those say compile-only"))
            .expect("reviewer validation line");
        assert!(line.contains("held brief"));
        assert!(line.contains("AGENTS.md"));
        assert!(line.contains("do not execute tests"));
        assert!(!reviewer.contains("run the covering checks"));
        assert!(reviewer.contains(
            "Make a scratch copy of a checkout with `git worktree add --detach` or `git clone`, never by copying the checkout directory."
        ));
        let worker = assignment(&row, Role::Worker).render().text;
        assert!(worker.contains(
            "Make a scratch copy of a checkout with `git worktree add --detach` or `git clone`, never by copying the checkout directory."
        ));
    }

    #[test]
    fn many_prerequisites_cost_one_command() {
        let row = fixture();
        let fact = |reference: String| crate::DependencyFact {
            task_id: format!("t-{reference}"),
            reference,
            phase: None,
            title: None,
            status: crate::DependencyState::Pending,
        };
        let references: Vec<String> = (1..=20).map(|n| format!("nucleus#4{n:02}")).collect();
        let dependencies = DependencyStatus {
            dependencies: references.iter().take(10).cloned().map(fact).collect(),
            ..DependencyStatus::default()
        };
        let readable: Vec<String> = references.clone();
        let prompt = Prompt {
            dependencies: &dependencies,
            readable_reports: &readable,
            ..assignment(&row, Role::Worker)
        };
        let text = prompt.render().text;
        assert_eq!(text.matches(" stage-report ").count(), 1);
        assert!(text.contains("stage-report REF"));
        let earlier = text
            .lines()
            .find(|line| line.starts_with("Earlier phase reports: "))
            .expect("earlier reports on one line");
        for n in 11..=20 {
            assert!(
                earlier.contains(&format!("nucleus#4{n:02}")),
                "nucleus#4{n:02}"
            );
        }
        for reference in &references {
            let lines = text.lines().filter(|line| line.contains(reference));
            assert_eq!(lines.count(), 1, "{reference}");
        }
        let prerequisites: usize = text
            .lines()
            .skip_while(|line| *line != "Recorded prerequisites")
            .take_while(|line| !line.starts_with("Earlier phase reports: "))
            .map(|line| line.len() + 1)
            .sum();
        assert!(
            prerequisites < 1_000,
            "prerequisites section is {prerequisites}"
        );
    }

    #[test]
    fn a_large_level_up_lane_is_context_only_until_the_brief_pins_it() {
        let row = fixture();
        let lane = Lane {
            key: "level-up".into(),
            version: 8,
            document: nucleus_store::planning::LaneDocument {
                title: "Level-up".into(),
                aim: "Run a focused quality pass.".into(),
                document: "## Round re-read\nFull evaluation and receipts.\n".repeat(3_500),
            },
            disposition: nucleus_store::planning::LaneDisposition::default(),
        };
        let mut lanes = LaneContext {
            memberships: vec![(lane.document.title.clone(), lane.document.aim.clone())],
            ..LaneContext::default()
        };
        let render = |lanes: &LaneContext| {
            Prompt {
                lanes,
                ..assignment(&row, Role::Worker)
            }
            .render()
        };
        let small = render(&lanes);
        assert!(
            small.text.contains(
                "Lane context — not scope authority: Level-up\nRun a focused quality pass."
            )
        );
        assert!(!small.text.contains("Full evaluation and receipts."));
        assert!(small.too_large().is_none());
        assert_eq!(small.size.total, small.text.encode_utf16().count());
        assert!(small.size.total < 10_000);
        lanes.pins.push(lane);
        let large = render(&lanes);
        assert!(
            large
                .text
                .contains("/scratch/task-test-run-1/lane-documents/level-up.md")
        );
        let cause = large.too_large().expect("oversize assignment is refused");
        assert_eq!(cause["largest"][0]["section"], "laneDocuments");
    }
}
