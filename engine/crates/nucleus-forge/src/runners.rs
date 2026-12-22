//! GitHub Actions evidence for jobs that were cancelled before acquiring a runner.

use nucleus_core::{Head, WorkflowRunRef};
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    Account, ForgeError, GitHub, MAX_CHECK_PAGES, PullState, PullTarget, RerunWrite,
    classify_rerun, raw_success,
    wire::{Checks, RunnerEvidence},
};

#[derive(Deserialize)]
struct Job {
    id: u64,
    run_id: u64,
    run_attempt: u64,
    head_sha: Head,
    check_run_url: String,
    status: String,
    conclusion: Option<String>,
    completed_at: Option<String>,
    steps: Vec<serde_json::Value>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    runner_id: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    runner_name: Option<String>,
}

#[derive(Deserialize)]
struct Annotation {
    message: String,
}

#[derive(Deserialize)]
struct Runs {
    total_count: usize,
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    #[serde(rename = "run_attempt")]
    attempt: u64,
    head_sha: Head,
    status: String,
}

impl GitHub {
    pub(super) async fn observe_runner_shortages(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        checks: &mut Checks,
    ) {
        let candidates = checks
            .runner_candidates(&target.branches.repository)
            .collect::<Vec<_>>();
        for (index, run, job_id) in candidates {
            let mut owned;
            let account = if let Some(account) = account.as_deref_mut() {
                account
            } else {
                let Ok(turn) = self.turn(false).await else {
                    return;
                };
                owned = turn;
                &mut owned
            };
            if let Ok(Some(evidence)) = self
                .runner_cancellation(account, target, head, run, job_id)
                .await
            {
                checks.set_runner_evidence(index, evidence);
            }
        }
    }

    async fn runner_cancellation(
        &self,
        account: &mut Account,
        target: &PullTarget,
        head: &Head,
        run: WorkflowRunRef,
        job_id: u64,
    ) -> Result<Option<RunnerEvidence>, ForgeError> {
        let job_url = self.repository_url(&target.branches, &format!("actions/jobs/{job_id}"))?;
        let job: Job = self.get_in(account, job_url).await?;
        if job.id != job_id || job.run_id != run.run_id {
            return Ok(None);
        }
        if job.head_sha != *head || job.run_attempt != run.run_attempt {
            return Ok(Some(RunnerEvidence::Stale));
        }
        if job.status != "completed"
            || job.conclusion.as_deref() != Some("cancelled")
            || !job.steps.is_empty()
            || job.runner_id.is_some_and(|id| id != 0)
            || job.runner_name.is_some_and(|name| !name.trim().is_empty())
        {
            return Ok(None);
        }
        let Some(check_id) = check_run_id(&job.check_run_url, target) else {
            return Ok(None);
        };
        let Some(completed_ms) = job
            .completed_at
            .as_deref()
            .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
            .and_then(|at| u64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok())
        else {
            return Ok(None);
        };
        for page in 1..=MAX_CHECK_PAGES {
            let url = self.repository_url(
                &target.branches,
                &format!("check-runs/{check_id}/annotations?per_page=100&page={page}"),
            )?;
            let annotations: Vec<Annotation> = self.get_in(account, url).await?;
            if annotations.iter().any(|annotation| {
                annotation
                    .message
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase()
                    .contains("was not acquired by runner")
            }) {
                return Ok(Some(RunnerEvidence::Unavailable(completed_ms)));
            }
            if annotations.len() < 100 {
                break;
            }
        }
        Ok(None)
    }

    /// Rerun failed jobs only while all Actions runs on the PR head are complete
    /// and the target run still refers to the observed GitHub attempt.
    pub async fn rerun_runner_shortage<Admission: Future<Output = bool>>(
        &self,
        target: &PullTarget,
        head: &Head,
        run: WorkflowRunRef,
        admit: impl FnOnce() -> Admission,
    ) -> RerunWrite {
        let reply = async {
            let mut account = self.turn(true).await?;
            let pull = self.pull_in(&mut account, target).await?;
            if pull.state != PullState::Open
                || pull.draft != Some(false)
                || pull.head.sha != *head
                || !self
                    .runner_rerun_is_current(&mut account, target, head, run)
                    .await?
            {
                return Err(ForgeError::Withheld);
            }
            let url = self.repository_url(
                &target.branches,
                &format!("actions/runs/{}/rerun-failed-jobs", run.run_id),
            )?;
            let request = self.client.post(url).json(&serde_json::json!({}));
            self.exchange(&mut account, request, Some(admit()), raw_success)
                .await
        }
        .await;
        classify_rerun(&reply)
    }

    async fn runner_rerun_is_current(
        &self,
        account: &mut Account,
        target: &PullTarget,
        head: &Head,
        target_run: WorkflowRunRef,
    ) -> Result<bool, ForgeError> {
        let mut matched = false;
        for page in 1..=MAX_CHECK_PAGES {
            let url = self.repository_url(
                &target.branches,
                &format!("actions/runs?head_sha={head}&per_page=100&page={page}"),
            )?;
            let runs: Runs = self.get_in(account, url).await?;
            for run in &runs.workflow_runs {
                if run.head_sha != *head || run.status != "completed" {
                    return Ok(false);
                }
                if run.id == target_run.run_id {
                    if run.attempt != target_run.run_attempt {
                        return Ok(false);
                    }
                    matched = true;
                }
            }
            if (page - 1) * 100 + runs.workflow_runs.len() >= runs.total_count {
                return Ok(matched);
            }
            if runs.workflow_runs.len() != 100 {
                break;
            }
        }
        Ok(false)
    }
}

fn check_run_id(value: &str, target: &PullTarget) -> Option<u64> {
    let url = reqwest::Url::parse(value).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("api.github.com") {
        return None;
    }
    let path = url.path_segments()?.collect::<Vec<_>>();
    let ["repos", owner, repo, "check-runs", id] = path.as_slice() else {
        return None;
    };
    if !target.branches.repository.matches(owner, repo) {
        return None;
    }
    id.parse().ok().filter(|id| *id > 0)
}
