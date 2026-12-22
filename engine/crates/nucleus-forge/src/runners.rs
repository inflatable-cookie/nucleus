//! GitHub Actions evidence for jobs that were cancelled before acquiring a
//! runner, and for the checks that failed only because of them.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use nucleus_core::{Head, ShortageFailure, ShortageLink, WorkflowRunRef};
use reqwest::header::ACCEPT;
use serde::{Deserialize, de::DeserializeOwned};

use crate::{
    Account, ForgeError, GitHub, MAX_CHECK_PAGES, NOT_A_WRITE, PullState, PullTarget, RerunWrite,
    classify_rerun, raw_success,
    wire::{Checks, RunnerCandidate, RunnerEvidence, timestamp_ms},
    workflow::{Link, Workflow},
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

#[derive(Deserialize)]
struct RunSource {
    id: u64,
    run_attempt: u64,
    head_sha: Head,
    path: String,
    event: String,
}

#[derive(Deserialize)]
struct Commit {
    sha: Head,
}

/// The job graph of one workflow run attempt.
enum Graph {
    Read(Workflow),
    Unusable(&'static str),
    /// Worth reading again.
    Unread(&'static str),
}

/// A failed read that says nothing about the evidence, so it can be repeated.
fn transient(error: &ForgeError) -> bool {
    match error {
        ForgeError::Http(_) | ForgeError::Deferred { .. } => true,
        ForgeError::Status(status) => status.is_server_error(),
        _ => false,
    }
}

impl GitHub {
    pub(super) async fn observe_runner_shortages(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        checks: &mut Checks,
    ) {
        let failed = checks.failed_checks();
        let mut unsettled = BTreeSet::new();
        let mut shortages: Vec<(RunnerCandidate, u64)> = Vec::new();
        for candidate in checks.runner_candidates(&target.branches.repository, &failed) {
            let evidence = self
                .runner_cancellation(account.as_deref_mut(), target, head, &candidate)
                .await;
            match evidence {
                Ok(Some(evidence)) => {
                    let (index, run) = (candidate.index, candidate.run);
                    if let RunnerEvidence::Unavailable(at) = evidence {
                        shortages.push((candidate, at));
                    } else {
                        unsettled.insert(run);
                    }
                    checks.set_runner_evidence(index, evidence);
                }
                Err(error) if transient(&error) => {
                    unsettled.insert(candidate.run);
                }
                Ok(None) | Err(_) => {}
            }
        }
        let mut graphs = BTreeMap::new();
        for failure in failed.iter().filter(|failure| failure.gating) {
            let run = failure.run;
            // The cancelled job is confirmed in the current attempt. Every job of
            // an earlier attempt started before it, so a later start also places
            // the failure in the current attempt.
            let causes = shortages
                .iter()
                .filter(|(cause, at)| {
                    cause.run == run && failure.started_ms.is_some_and(|started| started >= *at)
                })
                .collect::<Vec<_>>();
            let (Some(first_cancelled_ms), Some(last_cancelled_ms)) = (
                causes.iter().map(|(_, at)| *at).min(),
                causes.iter().map(|(_, at)| *at).max(),
            ) else {
                if unsettled.contains(&run) {
                    checks.set_runner_evidence(failure.index, RunnerEvidence::Unsettled);
                }
                continue;
            };
            let graph = match graphs.entry(run) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(
                    self.workflow_graph(account.as_deref_mut(), target, head, run)
                        .await,
                ),
            };
            let link = match graph {
                Graph::Unread(reason) => ShortageLink::Unread((*reason).to_owned()),
                Graph::Unusable(reason) => ShortageLink::Unproven((*reason).to_owned()),
                Graph::Read(workflow) => {
                    let cancelled = causes
                        .iter()
                        .map(|(cause, _)| cause.name.as_str())
                        .collect::<Vec<_>>();
                    let others = failed
                        .iter()
                        .filter(|other| !other.gating && other.run == run)
                        .map(|other| other.name.as_str())
                        .collect::<Vec<_>>();
                    match workflow.link(&failure.name, &cancelled, &others) {
                        Link::Needs(check) => ShortageLink::Needs(check),
                        Link::Unmapped(reason) => ShortageLink::Unproven(reason),
                        // It may still need a job whose evidence isn't in yet.
                        Link::Independent if unsettled.contains(&run) => {
                            checks.set_runner_evidence(failure.index, RunnerEvidence::Unsettled);
                            continue;
                        }
                        Link::Independent => continue,
                    }
                }
            };
            checks.set_runner_evidence(
                failure.index,
                RunnerEvidence::Failed {
                    first_cancelled_ms,
                    last_cancelled_ms,
                    failure: ShortageFailure {
                        check: failure.name.clone(),
                        run,
                        link,
                    },
                },
            );
        }
    }

    /// Read the `needs:` graph from the run's workflow file at the PR head, once
    /// that file is known to be the one GitHub ran.
    async fn workflow_graph(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        run: WorkflowRunRef,
    ) -> Graph {
        let read = async {
            let url =
                self.repository_url(&target.branches, &format!("actions/runs/{}", run.run_id))?;
            let source: RunSource = self.read_in(account.as_deref_mut(), url).await?;
            if source.id != run.run_id
                || source.run_attempt != run.run_attempt
                || source.head_sha != *head
            {
                return Ok(Graph::Unread("GitHub reported another attempt of the run"));
            }
            let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"/._- ".contains(&byte);
            if !source.path.starts_with(".github/workflows/") || !source.path.bytes().all(plain) {
                return Ok(Graph::Unusable(
                    "the run doesn't name a workflow file in this repository",
                ));
            }
            let ran_from_head = match source.event.as_str() {
                "push" | "workflow_dispatch" => true,
                "pull_request" | "pull_request_review" | "pull_request_review_comment" => {
                    self.base_file_is_in_head(account.as_deref_mut(), target, head, &source.path)
                        .await?
                }
                _ => false,
            };
            if !ran_from_head {
                return Ok(Graph::Unusable(
                    "GitHub may have run a different version of the workflow file",
                ));
            }
            let url = self.repository_url(
                &target.branches,
                &format!("contents/{}?ref={head}", source.path),
            )?;
            let request = self
                .client
                .get(url)
                .header(ACCEPT, "application/vnd.github.raw+json");
            let (_, file) = match account {
                Some(account) => {
                    self.exchange(account, request, NOT_A_WRITE, raw_success)
                        .await?
                }
                None => self.request(request, NOT_A_WRITE, raw_success).await?,
            };
            Ok(std::str::from_utf8(&file)
                .ok()
                .and_then(Workflow::parse)
                .map_or(
                    Graph::Unusable("the workflow file's job graph couldn't be parsed"),
                    Graph::Read,
                ))
        };
        read.await.unwrap_or_else(|error: ForgeError| {
            let reason = "the workflow file couldn't be read";
            if transient(&error) {
                Graph::Unread(reason)
            } else {
                Graph::Unusable(reason)
            }
        })
    }

    /// Whether the head already holds the base's latest change to `path`.
    ///
    /// GitHub runs these events from a merge of the head into the base, and
    /// reports only the head. With no newer base change, no merge made since the
    /// PR opened can have altered the head's version of the file.
    async fn base_file_is_in_head(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        path: &str,
    ) -> Result<bool, ForgeError> {
        let mut url = self.repository_url(&target.branches, "commits")?;
        url.query_pairs_mut()
            .append_pair("sha", &target.branches.base)
            .append_pair("path", path)
            .append_pair("per_page", "1");
        let latest: Vec<Commit> = self.read_in(account.as_deref_mut(), url).await?;
        match latest.first() {
            Some(commit) => {
                self.compare(account, &target.branches, &commit.sha, head)
                    .await
            }
            None => Ok(true),
        }
    }

    async fn read_in<T: DeserializeOwned>(
        &self,
        account: Option<&mut Account>,
        url: reqwest::Url,
    ) -> Result<T, ForgeError> {
        match account {
            Some(account) => self.get_in(account, url).await,
            None => self.get(url).await,
        }
    }

    async fn runner_cancellation(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        candidate: &RunnerCandidate,
    ) -> Result<Option<RunnerEvidence>, ForgeError> {
        let (run, job_id) = (candidate.run, candidate.job_id);
        let job_url = self.repository_url(&target.branches, &format!("actions/jobs/{job_id}"))?;
        let job: Job = self.read_in(account.as_deref_mut(), job_url).await?;
        if job.id != job_id || job.run_id != run.run_id {
            return Ok(None);
        }
        if job.head_sha != *head || job.run_attempt != run.run_attempt {
            return Ok(Some(RunnerEvidence::Unsettled));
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
        let Some(completed_ms) = job.completed_at.as_deref().and_then(timestamp_ms) else {
            return Ok(None);
        };
        for page in 1..=MAX_CHECK_PAGES {
            let url = self.repository_url(
                &target.branches,
                &format!("check-runs/{check_id}/annotations?per_page=100&page={page}"),
            )?;
            let annotations: Vec<Annotation> = self.read_in(account.as_deref_mut(), url).await?;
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
