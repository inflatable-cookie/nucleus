//! GitHub Actions evidence for jobs that were cancelled before acquiring a
//! runner, and for the checks that failed only because of them.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fmt::Write as _,
    sync::Arc,
};

use nucleus_core::{
    Head, ShortageFailure, ShortageLink, ShortageProof, StarvedJob, WorkflowRunRef,
};
use reqwest::header::ACCEPT;
use serde::{Deserialize, de::DeserializeOwned};

use crate::{
    Account, ForgeError, GitHub, MAX_CHECK_PAGES, NOT_A_WRITE, PullState, PullTarget, RerunWrite,
    classify_rerun, raw_success,
    wire::{Checks, FailedCheck, RunnerCandidate, RunnerEvidence, timestamp_ms},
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
    head_sha: Head,
    path: String,
    event: String,
}

#[derive(Deserialize)]
struct BaseChanges {
    total_commits: usize,
    commits: Vec<BaseCommit>,
}

#[derive(Deserialize)]
struct BaseCommit {
    sha: Head,
    parents: Vec<Parent>,
}

#[derive(Deserialize)]
struct Parent {
    sha: Head,
}

/// The job graph of one workflow run.
enum Graph {
    Read(Arc<Workflow>),
    Unusable(&'static str),
    /// Worth reading again.
    Unread(&'static str),
}

/// A cancelled check a later failure could depend on.
struct Cause {
    check: RunnerCandidate,
    cancelled_ms: u64,
    /// GitHub confirmed that the job never had a runner.
    confirmed: bool,
}

fn names<'a>(causes: &[&'a Cause]) -> Vec<&'a str> {
    causes
        .iter()
        .map(|cause| cause.check.name.as_str())
        .collect()
}

/// What ties a failed check to the jobs confirmed to have had no runner.
fn confirmed_link(
    graph: &Graph,
    failed: &FailedCheck,
    causes: &[&Cause],
    others: &[&str],
    proof: Option<&ShortageProof>,
) -> Option<ShortageLink> {
    if causes.is_empty() {
        return None;
    }
    // Every attempt of a run has the same job graph, so a link shown before
    // still holds. In another attempt it may also need a job that really failed.
    let proven = proof
        .into_iter()
        .flat_map(|proof| &proof.needs)
        .find(|earlier| {
            earlier.check == failed.name
                && (earlier.run == failed.run
                    || (earlier.run.run_id == failed.run.run_id && others.is_empty()))
                && matches!(&earlier.link, ShortageLink::Needs(name) if names(causes).contains(&name.as_str()))
        });
    match graph {
        Graph::Unread(_) | Graph::Unusable(_) if proven.is_some() => {
            proven.map(|earlier| earlier.link.clone())
        }
        Graph::Unread(reason) => Some(ShortageLink::Unread((*reason).to_owned())),
        Graph::Unusable(reason) => Some(ShortageLink::Unproven((*reason).to_owned())),
        Graph::Read(workflow) => match workflow.link(&failed.name, &names(causes), others) {
            Link::Needs(name) => Some(ShortageLink::Needs(name)),
            Link::Unmapped(reason) => Some(ShortageLink::Unproven(reason)),
            Link::Independent => None,
        },
    }
}

/// A cancelled check with unread evidence that the failed one could depend on.
fn unconfirmed_cause(
    graph: &Graph,
    failed: &str,
    causes: &[&Cause],
    others: &[&str],
) -> Option<String> {
    let first = causes.first()?.check.name.clone();
    match graph {
        Graph::Unread(_) | Graph::Unusable(_) => Some(first),
        Graph::Read(workflow) => match workflow.link(failed, &names(causes), others) {
            Link::Needs(name) => Some(name),
            Link::Unmapped(_) => Some(first),
            Link::Independent => None,
        },
    }
}

/// Safe to place in a URL path and a query as it stands.
fn is_plain(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"/._- ".contains(&byte))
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
        let cancelled = self
            .cancelled_checks(account.as_deref_mut(), target, head, checks, &failed)
            .await;
        let proof = target.shortage.as_ref().filter(|proof| proof.head == *head);
        let mut graphs = BTreeMap::new();
        for failure in failed.iter().filter(|failure| failure.gating) {
            let run = failure.run;
            // A confirmed job is in the current attempt. Every job of an earlier
            // attempt started before it, so a later start also places the
            // failure in the current attempt. An earlier start rules it out.
            let (confirmed, unconfirmed): (Vec<_>, Vec<_>) = cancelled
                .iter()
                .filter(|cause| {
                    cause.check.run == run
                        && failure
                            .started_ms
                            .is_some_and(|started| started >= cause.cancelled_ms)
                })
                .partition(|cause| cause.confirmed);
            if confirmed.is_empty() && unconfirmed.is_empty() {
                continue;
            }
            let graph = match graphs.entry(run) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(
                    self.workflow_graph(account.as_deref_mut(), target, head, run)
                        .await,
                ),
            };
            let others = failed
                .iter()
                .filter(|other| !other.gating && other.run == run)
                .map(|other| other.name.as_str())
                .collect::<Vec<_>>();
            let link = match confirmed_link(graph, failure, &confirmed, &others, proof) {
                Some(link) => link,
                // It doesn't belong to a confirmed shortage. Reading the other
                // cancellations again may still tie it to one.
                None => match unconfirmed_cause(graph, &failure.name, &unconfirmed, &others) {
                    Some(name) => ShortageLink::Unconfirmed(name),
                    None => continue,
                },
            };
            let causes = if matches!(link, ShortageLink::Unconfirmed(_)) {
                &unconfirmed
            } else {
                &confirmed
            };
            let times = causes
                .iter()
                .map(|cause| cause.cancelled_ms)
                .collect::<BTreeSet<_>>();
            let (Some(first_cancelled_ms), Some(last_cancelled_ms)) =
                (times.first().copied(), times.last().copied())
            else {
                continue;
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

    /// Confirm cancelled checks. One whose evidence can't be read this time is
    /// kept, since a later failure may still depend on it.
    async fn cancelled_checks(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        checks: &mut Checks,
        failed: &[FailedCheck],
    ) -> Vec<Cause> {
        let mut cancelled: Vec<Cause> = Vec::new();
        for check in checks.runner_candidates(&target.branches.repository, failed) {
            let evidence = self
                .runner_cancellation(account.as_deref_mut(), target, head, &check)
                .await;
            let confirmed_ms = match &evidence {
                Ok(Some(RunnerEvidence::Unavailable(at))) => Some(*at),
                Ok(Some(_)) => None,
                Err(error) if transient(error) => None,
                Ok(None) | Err(_) => continue,
            };
            if let Ok(Some(evidence)) = evidence {
                checks.set_runner_evidence(check.index, evidence);
            }
            if let Some(cancelled_ms) = confirmed_ms {
                checks.starved.push(StarvedJob {
                    job_id: check.job_id,
                    run: check.run,
                    cancelled_ms,
                });
            }
            if let Some(cancelled_ms) = confirmed_ms.or(check.completed_ms) {
                cancelled.push(Cause {
                    check,
                    cancelled_ms,
                    confirmed: confirmed_ms.is_some(),
                });
            }
        }
        cancelled
    }

    /// Read the `needs:` graph from the run's workflow file at the PR head, once
    /// that file is known to be the one GitHub ran. Every attempt of a run uses
    /// the same file, so a proven graph is kept.
    async fn workflow_graph(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        run: WorkflowRunRef,
    ) -> Graph {
        let read = async {
            let run_url =
                self.repository_url(&target.branches, &format!("actions/runs/{}", run.run_id))?;
            let proven = self.workflows.lock().await;
            if let Some((_, workflow)) = proven.iter().find(|(url, _)| *url == run_url) {
                return Ok(Graph::Read(Arc::clone(workflow)));
            }
            drop(proven);
            let source: RunSource = self
                .read_in(account.as_deref_mut(), run_url.clone())
                .await?;
            if source.id != run.run_id
                || source.head_sha != *head
                || !source.path.starts_with(".github/workflows/")
                || !is_plain(&source.path)
            {
                return Ok(Graph::Unusable(
                    "the run doesn't name a workflow file at this head",
                ));
            }
            let ran_from_head = match source.event.as_str() {
                "push" | "workflow_dispatch" => true,
                "pull_request" | "pull_request_review" | "pull_request_review_comment" => {
                    self.merges_keep_file(account.as_deref_mut(), target, head, &source.path)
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
            let Some(workflow) = std::str::from_utf8(&file).ok().and_then(Workflow::parse) else {
                return Ok(Graph::Unusable(
                    "the workflow file's job graph couldn't be parsed",
                ));
            };
            let workflow = Arc::new(workflow);
            let mut proven = self.workflows.lock().await;
            if proven.len() == 64 {
                proven.pop_front();
            }
            proven.push_back((run_url, Arc::clone(&workflow)));
            Ok(Graph::Read(workflow))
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

    /// Whether every merge GitHub could have made of this head into its base
    /// holds the head's version of `path`.
    ///
    /// Pull request events run from such a merge, but GitHub reports only the
    /// head. The base's tip at that time is either in the head, which makes the
    /// merge identical to the head, or among the commits the head lacks. So the
    /// file is read at each of those, because a path's own history can leave out
    /// a change that a later merge undid.
    async fn merges_keep_file(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        path: &str,
    ) -> Result<bool, ForgeError> {
        let base = &target.branches.base;
        if !is_plain(base) {
            return Ok(false);
        }
        let url = self.repository_url(
            &target.branches,
            &format!("compare/{head}...{base}?per_page=100"),
        )?;
        let changes: BaseChanges = self.read_in(account.as_deref_mut(), url).await?;
        if changes.commits.len() != changes.total_commits {
            return Ok(false);
        }
        let ahead = changes
            .commits
            .iter()
            .map(|commit| commit.sha.to_string())
            .collect::<BTreeSet<_>>();
        // Commits in the head that these build on, which include any merge base.
        let shared = changes
            .commits
            .iter()
            .flat_map(|commit| &commit.parents)
            .map(|parent| parent.sha.to_string())
            .filter(|sha| !ahead.contains(sha))
            .collect::<BTreeSet<_>>();
        let mut files = String::new();
        for (index, sha) in std::iter::once(head.to_string())
            .chain(ahead)
            .chain(shared)
            .enumerate()
        {
            let _ = write!(
                files,
                " f{index}:object(expression:\"{sha}:{path}\"){{oid}}"
            );
        }
        // A base that was replaced can have had commits its history no longer shows.
        let query = format!(
            "query($owner:String!,$repo:String!,$number:Int!){{repository(owner:$owner,name:$repo){{
              pullRequest(number:$number){{timelineItems(last:1,itemTypes:[BASE_REF_CHANGED_EVENT,BASE_REF_FORCE_PUSHED_EVENT,AUTOMATIC_BASE_CHANGE_SUCCEEDED_EVENT]){{nodes{{__typename}}}}}}{files}
            }}}}"
        );
        let Some(facts) = self
            .query_pull(account, target, &query, false, None)
            .await?
            .repository()
        else {
            return Ok(false);
        };
        let base_kept = facts
            .pointer("/pullRequest/timelineItems/nodes")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty);
        let file = |index: usize| facts[format!("f{index}")]["oid"].as_str();
        let ahead = changes.commits.len();
        let count = files.matches(":object(").count();
        let all = |mut range: std::ops::Range<usize>, wanted: Option<&str>| {
            wanted.is_some() && range.all(|index| file(index) == wanted)
        };
        // Either the base always had the head's version, or it never changed its own.
        Ok(
            base_kept
                && file(0).is_some()
                && (all(1..ahead + 1, file(0)) || all(1..count, file(1))),
        )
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

    /// Whether GitHub cancelled the job because no runner took it. A finished
    /// job's record never changes, so one confirmed earlier isn't read again.
    async fn runner_cancellation(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
        candidate: &RunnerCandidate,
    ) -> Result<Option<RunnerEvidence>, ForgeError> {
        let (run, job_id) = (candidate.run, candidate.job_id);
        let known = target
            .shortage
            .iter()
            .filter(|proof| proof.head == *head)
            .flat_map(|proof| &proof.jobs)
            .find(|job| job.job_id == job_id);
        if let Some(known) = known {
            return Ok(Some(if known.run == run {
                RunnerEvidence::Unavailable(known.cancelled_ms)
            } else {
                RunnerEvidence::Stale
            }));
        }
        let job_url = self.repository_url(&target.branches, &format!("actions/jobs/{job_id}"))?;
        let job: Job = self.read_in(account.as_deref_mut(), job_url).await?;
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

    /// Rerun `run`'s failed jobs only while all Actions runs on the PR head are
    /// complete and every run in `observed` is still at that GitHub attempt.
    pub async fn rerun_runner_shortage<Admission: Future<Output = bool>>(
        &self,
        target: &PullTarget,
        head: &Head,
        run: u64,
        observed: &[WorkflowRunRef],
        admit: impl FnOnce() -> Admission,
    ) -> RerunWrite {
        let reply = async {
            let mut account = self.turn(true).await?;
            let pull = self.pull_in(&mut account, target).await?;
            if pull.state != PullState::Open
                || pull.draft != Some(false)
                || pull.head.sha != *head
                || !self
                    .runner_rerun_is_current(&mut account, target, head, observed)
                    .await?
            {
                return Err(ForgeError::Withheld);
            }
            let url = self.repository_url(
                &target.branches,
                &format!("actions/runs/{run}/rerun-failed-jobs"),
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
        observed: &[WorkflowRunRef],
    ) -> Result<bool, ForgeError> {
        let runs = self.runs_on_head(Some(account), target, head).await?;
        Ok(runs.is_some_and(|runs| {
            runs.iter().all(|run| run.status == "completed")
                && observed.iter().all(|wanted| {
                    runs.iter()
                        .any(|run| run.id == wanted.run_id && run.attempt == wanted.run_attempt)
                })
        }))
    }

    /// Whether GitHub shows a later attempt for every one of these runs. It
    /// reads the head's runs, so it doesn't matter which checks gate the merge.
    ///
    /// # Errors
    /// Returns an error when the runs can't be read.
    pub async fn reruns_settled(
        &self,
        target: &PullTarget,
        head: &Head,
        sent: &[WorkflowRunRef],
    ) -> Result<bool, ForgeError> {
        let runs = self.runs_on_head(None, target, head).await?;
        Ok(runs.is_some_and(|runs| {
            sent.iter().all(|sent| {
                runs.iter()
                    .any(|run| run.id == sent.run_id && run.attempt > sent.run_attempt)
            })
        }))
    }

    /// Every Actions run on the head, or `None` when the list isn't complete.
    async fn runs_on_head(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        head: &Head,
    ) -> Result<Option<Vec<Run>>, ForgeError> {
        let mut found = Vec::new();
        for page in 1..=MAX_CHECK_PAGES {
            let url = self.repository_url(
                &target.branches,
                &format!("actions/runs?head_sha={head}&per_page=100&page={page}"),
            )?;
            let runs: Runs = self.read_in(account.as_deref_mut(), url).await?;
            let full = runs.workflow_runs.len() == 100;
            found.extend(runs.workflow_runs);
            if found.iter().any(|run| run.head_sha != *head) {
                return Ok(None);
            }
            if found.len() >= runs.total_count {
                return Ok(Some(found));
            }
            if !full {
                break;
            }
        }
        Ok(None)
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
