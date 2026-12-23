//! Observe GitHub pull requests and merge only at the authorized head.

#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::allow_attributes, clippy::unreachable)
)]

mod review;
mod runners;
mod wire;
mod workflow;

pub use review::{
    AuthenticatedGitHubUser, ReviewBinding, ReviewError, ReviewWrite, VerifiedReview,
};

use std::{
    collections::{BTreeMap, VecDeque},
    num::NonZeroU64,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nucleus_core::{
    Action, CheckState, Forge, Head, Observation, Observed, ShortageProof, Task, decide,
};
use reqwest::{
    Client, IntoUrl, RequestBuilder, Response, StatusCode, Url,
    header::{ACCEPT, AUTHORIZATION, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH, RETRY_AFTER},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use tokio::sync::{Mutex, MutexGuard, OnceCell};
use wire::{GraphReply, Pull, PullState};

const BODY_LIMIT: usize = 2 * 1024 * 1024;
const API_VERSION: &str = "2026-03-10";
const MAX_CHECK_PAGES: usize = 10;
const CHECKS_QUERY: &str = "
  query($owner:String!,$repo:String!,$number:Int!,$namedChecks:Boolean!,$after:String){
    repository(owner:$owner,name:$repo){
      pullRequest(number:$number){
        headRefOid baseRefName baseRefOid isDraft state mergeable mergeStateStatus reviewDecision
        statusCheckRollup{
          state
          contexts(first:100,after:$after) @include(if:$namedChecks){
            pageInfo{hasNextPage endCursor}
            nodes{
              __typename
              ... on CheckRun{name detailsUrl startedAt completedAt conclusion isRequired(pullRequestNumber:$number) steps(first:1){totalCount} checkSuite{workflowRun{databaseId runAttempt}}}
              ... on StatusContext{context state isRequired(pullRequestNumber:$number)}
            }
          }
        }
      }
    }
  }
";
const MERGE_COMMIT_QUERY: &str = "
  query($owner:String!,$repo:String!,$number:Int!){
    repository(owner:$owner,name:$repo){
      pullRequest(number:$number){
        headRefOid baseRefName state mergeCommit{oid}
      }
    }
  }
";

#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("pull request identity does not match the configured repository and branches")]
    Identity,
    #[error("the external merge commit is no longer on the task’s base branch")]
    UnpublishedMerge,
    #[error(
        "the merged pull request source could not be verified against the task’s recorded head"
    )]
    UnverifiedSource,
    #[error("GitHub reported a different pull request base")]
    BaseChanged,
    #[error("GitHub refused the original head and the readback still shows it")]
    HeadNotRefreshed,
    #[error("more than one open pull request matches the task branch")]
    Ambiguous,
    #[error("GitHub credential cannot be used as a bearer")]
    Credential,
    #[error("GitHub returned an incomplete or inconsistent response")]
    Incomplete,
    #[error("GitHub rejected the GraphQL checks query")]
    GraphQlRejected,
    #[error("GitHub response exceeded the read limit")]
    Oversize,
    #[error("GitHub deferred requests until {until:?}")]
    Deferred { until: SystemTime },
    #[error("The GitHub write was withheld before it was sent")]
    Withheld,
    #[error("GitHub request failed ({kind})", kind = http_failure(.0))]
    Http(#[from] reqwest::Error),
    #[error("GitHub returned HTTP {0}")]
    Status(StatusCode),
    #[error("GitHub response could not be decoded ({category:?} at {line}:{column})")]
    Decode {
        category: serde_json::error::Category,
        line: usize,
        column: usize,
    },
}

fn http_failure(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connection"
    } else {
        "transport"
    }
}

/// Observed state of a pull request named as the fix for a deterministic base failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixPullState {
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RerunWrite {
    Queued,
    Refused { status: StatusCode },
    Unknown,
    Deferred { until: SystemTime },
    Withheld,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeWrite {
    Skipped,
    Merged { commit: Head },
    HeadMismatch,
    Refused { status: StatusCode },
    Unknown,
    Deferred { until: SystemTime },
    Withheld,
}

#[derive(Debug)]
pub struct MergeAttempt {
    pub write: MergeWrite,
    /// Verified REST base tip when preflight skipped the write.
    pub skipped_base: Option<Head>,
    readback: MergeReadback,
}

#[derive(Debug)]
enum MergeReadback {
    Ready(Result<Forge, ForgeError>),
    Pending(PullTarget),
}

impl MergeAttempt {
    fn skipped(base: Head, observed: Result<Forge, ForgeError>) -> Self {
        Self {
            write: MergeWrite::Skipped,
            skipped_base: Some(base),
            readback: MergeReadback::Ready(observed),
        }
    }

    /// Read the outcome independently of the write reply. Commit a positive
    /// receipt to the task's journal before calling this method.
    pub async fn readback(self, forge: &GitHub) -> (MergeWrite, Result<Forge, ForgeError>) {
        let observed = match self.readback {
            MergeReadback::Ready(observed) => observed,
            MergeReadback::Pending(target) => forge.observe_for_merge(&target).await,
        };
        (self.write, observed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branches {
    repository: Repository,
    base: String,
    head: Option<String>,
}

impl Branches {
    /// Bind repository identity and both branch names before reading a PR.
    ///
    /// # Errors
    /// Returns an error for an invalid repository or empty branch names.
    pub fn new(repository: &str, base: &str, head: &str) -> Result<Self, ForgeError> {
        if head.is_empty() {
            return Err(ForgeError::Identity);
        }
        Self::scoped(repository, base, Some(head.into()))
    }

    /// Bind an existing PR by number within the repository and base. Its source
    /// branch was created outside the engine.
    /// # Errors
    /// Returns an error for an invalid repository or empty base branch.
    pub fn for_review_entry(repository: &str, base: &str) -> Result<Self, ForgeError> {
        Self::scoped(repository, base, None)
    }

    fn scoped(repository: &str, base: &str, head: Option<String>) -> Result<Self, ForgeError> {
        if base.is_empty() {
            return Err(ForgeError::Identity);
        }
        Ok(Self {
            repository: Repository::parse(repository)?,
            base: base.into(),
            head,
        })
    }

    /// Parse a pull request URL from the configured repository.
    ///
    /// # Errors
    /// Returns an error unless the URL names a GitHub PR in this repository.
    pub fn target(&self, value: &str) -> Result<PullTarget, ForgeError> {
        Ok(PullTarget {
            branches: self.clone(),
            number: self.repository.pull_number(value)?,
            shortage: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Repository {
    owner: String,
    name: String,
}

impl Repository {
    fn parse(repository: &str) -> Result<Self, ForgeError> {
        let (owner, name) = repository.split_once('/').ok_or(ForgeError::Identity)?;
        let component = |value: &str| {
            !value.is_empty()
                && value != "."
                && value != ".."
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        };
        if !component(owner) || !component(name) {
            return Err(ForgeError::Identity);
        }
        Ok(Self {
            owner: owner.into(),
            name: name.into(),
        })
    }

    fn matches(&self, owner: &str, name: &str) -> bool {
        self.owner.eq_ignore_ascii_case(owner) && self.name.eq_ignore_ascii_case(name)
    }

    fn matches_full_name(&self, value: &str) -> bool {
        value
            .split_once('/')
            .is_some_and(|(owner, name)| self.matches(owner, name))
    }

    fn matches_ref(&self, reference: &wire::GitRef) -> bool {
        reference
            .repo
            .as_ref()
            .is_some_and(|repo| self.matches_full_name(&repo.full_name))
    }

    fn pull_number(&self, value: &str) -> Result<i32, ForgeError> {
        let url = Url::parse(value).map_err(|_| ForgeError::Identity)?;
        if url.scheme() != "https"
            || url.host_str() != Some("github.com")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ForgeError::Identity);
        }
        let parts = url
            .path_segments()
            .ok_or(ForgeError::Identity)?
            .collect::<Vec<_>>();
        let [owner, repo, "pull", number] = parts.as_slice() else {
            return Err(ForgeError::Identity);
        };
        let number = number.parse::<i32>().map_err(|_| ForgeError::Identity)?;
        if number <= 0 || !self.matches(owner, repo) {
            return Err(ForgeError::Identity);
        }
        Ok(number)
    }

    fn pull_path(&self, number: i32) -> String {
        format!("repos/{}/{}/pulls/{number}", self.owner, self.name)
    }
}

#[derive(Debug, Clone)]
pub struct PullTarget {
    branches: Branches,
    number: i32,
    shortage: Option<ShortageProof>,
}

/// The same pull request. What is proven about its checks isn't its identity.
impl PartialEq for PullTarget {
    fn eq(&self, other: &Self) -> bool {
        self.branches == other.branches && self.number == other.number
    }
}

impl Eq for PullTarget {}

impl PullTarget {
    /// Keep what is already proven about a runner shortage on this pull request.
    #[must_use]
    pub fn with_shortage(self, shortage: Option<ShortageProof>) -> Self {
        Self { shortage, ..self }
    }

    #[must_use]
    pub const fn number(&self) -> i32 {
        self.number
    }

    #[must_use]
    pub fn canonical_url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.branches.repository.owner, self.branches.repository.name, self.number
        )
    }

    fn path(&self) -> String {
        self.branches.repository.pull_path(self.number)
    }

    fn verify(&self, pull: &Pull) -> Result<(), ForgeError> {
        if self.branches.head.as_ref().is_some_and(|head| {
            *head != pull.head.branch || !self.branches.repository.matches_ref(&pull.head)
        }) {
            return Err(ForgeError::Identity);
        }
        if pull.base.branch != self.branches.base {
            return Err(ForgeError::BaseChanged);
        }
        Ok(())
    }
}

pub struct GitHub {
    auth: HeaderValue,
    account: SharedAccount,
    accounts: Arc<OnceCell<Mutex<BTreeMap<NonZeroU64, SharedAccount>>>>,
    ancestors: Mutex<VecDeque<Url>>,
    /// Job graphs already proven for a workflow run. Reruns keep the same one.
    workflows: Mutex<VecDeque<(Url, Arc<workflow::Workflow>)>>,
    client: Client,
    origin: String,
    write_pacing: Duration,
}

impl std::fmt::Debug for GitHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHub")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

/// The gap this client keeps between writes on one account.
const WRITE_PACING: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
struct PublishedBranch {
    name: String,
    commit: PublishedCommit,
}

#[derive(Deserialize)]
struct PublishedCommit {
    sha: Head,
}

impl GitHub {
    /// Configure the GitHub client using a caller-owned bearer.
    ///
    /// # Errors
    /// Returns an error if the bearer or HTTP client cannot be configured.
    pub fn new(bearer: &str) -> Result<Self, ForgeError> {
        Self::with_origin(bearer, "https://api.github.com".into())
    }

    /// Build a fixture client with a synthetic credential and local endpoint.
    ///
    /// # Errors
    /// Returns an error unless the endpoint is loopback.
    #[cfg(feature = "loopback-fixture")]
    pub fn loopback_fixture(address: std::net::SocketAddr) -> Result<Self, ForgeError> {
        if !address.ip().is_loopback() {
            return Err(ForgeError::Identity);
        }
        Self::with_origin("fixture-token", format!("http://{address}"))
    }

    fn with_origin(bearer: &str, origin: String) -> Result<Self, ForgeError> {
        let auth = Self::authorization(bearer)?;
        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "x-github-api-version",
            HeaderValue::from_static(API_VERSION),
        );
        let client = Client::builder()
            .default_headers(headers)
            .user_agent("nucleus-engine")
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            client,
            auth,
            account: Arc::default(),
            accounts: Arc::default(),
            origin,
            ancestors: Mutex::default(),
            workflows: Mutex::default(),
            write_pacing: WRITE_PACING,
        })
    }

    /// Pace writes closer together than production for a loopback fixture.
    #[cfg(feature = "loopback-fixture")]
    #[must_use]
    pub fn with_write_pacing(mut self, pacing: Duration) -> Self {
        self.write_pacing = pacing;
        self
    }

    fn authorization(bearer: &str) -> Result<HeaderValue, ForgeError> {
        if bearer.is_empty() {
            return Err(ForgeError::Credential);
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {bearer}"))
            .map_err(|_| ForgeError::Credential)?;
        auth.set_sensitive(true);
        Ok(auth)
    }

    /// Find the open PR on a task branch before a worker report is available.
    ///
    /// # Errors
    /// Returns an error for an ambiguous list or unreadable response.
    pub async fn find_open(&self, branches: &Branches) -> Result<Option<PullTarget>, ForgeError> {
        #[derive(Deserialize)]
        struct Listed {
            html_url: String,
        }
        let mut url = self.repository_url(branches, "pulls")?;
        let head = branches.head.as_ref().ok_or(ForgeError::Identity)?;
        let head = format!("{}:{head}", branches.repository.owner);
        url.query_pairs_mut().extend_pairs([
            ("state", "open"),
            ("head", &head),
            ("base", &branches.base),
            ("per_page", "2"),
        ]);
        let listed: Vec<Listed> = self.get(url).await?;
        match listed.as_slice() {
            [] => Ok(None),
            [pull] => Ok(Some(branches.target(&pull.html_url)?)),
            _ => Err(ForgeError::Ambiguous),
        }
    }

    /// Check for any open PR from the task branch, including drafts and other bases.
    ///
    /// # Errors
    /// Returns an error if the forge cannot verify the lookup.
    pub async fn has_open_branch_pr(&self, branches: &Branches) -> Result<bool, ForgeError> {
        let head = branches.head.as_ref().ok_or(ForgeError::Identity)?;
        // Unlike the REST head filter, headRefName also detects a same-named
        // branch from a fork, and the query deliberately leaves the base unconstrained.
        let query = "query($owner:String!,$repo:String!,$head:String!){
          repository(owner:$owner,name:$repo){
            pullRequests(headRefName:$head,states:OPEN,first:1){totalCount}
          }
        }";
        let graph = self
            .graph(
                query,
                json!({
                    "owner": branches.repository.owner, "repo": branches.repository.name, "head": head
                }),
            )
            .await?;
        graph.has_open_branch_pr()
    }

    /// Verify that the merge commit belongs to the current base of this exact pull request.
    ///
    /// # Errors
    /// Returns an error if publication cannot be confirmed.
    pub async fn verify_merge_base(
        &self,
        target: &PullTarget,
        commit: &Head,
    ) -> Result<(), ForgeError> {
        let branches = &target.branches;
        let tip = self.branch_head(branches, &branches.base).await?;
        if &tip != commit && !self.contains(branches, commit, &tip).await? {
            return Err(ForgeError::UnpublishedMerge);
        }
        Ok(())
    }

    /// Confirm the advertised PR ref before using an immutable ancestry proof.
    ///
    /// # Errors
    /// Returns an error when GitHub cannot verify the ref or comparison.
    pub async fn pull_descends_from(
        &self,
        target: &PullTarget,
        recorded: &Head,
        merged: &Head,
    ) -> Result<bool, ForgeError> {
        #[derive(Deserialize)]
        struct Reference {
            #[serde(rename = "ref")]
            name: String,
            object: Object,
        }
        #[derive(Deserialize)]
        struct Object {
            #[serde(rename = "type")]
            kind: String,
            sha: Head,
        }
        let name = format!("pull/{}/head", target.number);
        let url = self.repository_url(&target.branches, &format!("git/ref/{name}"))?;
        let reference: Reference = self.get(url).await?;
        if reference.name != format!("refs/{name}") || reference.object.kind != "commit" {
            return Err(ForgeError::Identity);
        }
        if reference.object.sha != *merged {
            return Ok(false);
        }
        self.contains(&target.branches, recorded, merged).await
    }

    /// Read a branch head through the authenticated canonical repository.
    ///
    /// # Errors
    /// Returns an error if the branch or its advertised head is unavailable.
    pub async fn branch_head(&self, branches: &Branches, name: &str) -> Result<Head, ForgeError> {
        let mut url = self.repository_url(branches, "branches")?;
        url.path_segments_mut()
            .map_err(|()| ForgeError::Incomplete)?
            .push(name);
        let branch: PublishedBranch = self.get(url).await?;
        if branch.name != name {
            return Err(ForgeError::Identity);
        }
        Ok(branch.commit.sha)
    }

    /// Enumerate origin branches to find a published source after the task branch moved.
    ///
    /// # Errors
    /// Returns an error if the complete branch list cannot be read.
    pub async fn published_branches(
        &self,
        branches: &Branches,
    ) -> Result<Vec<(String, Head)>, ForgeError> {
        let mut heads = Vec::new();
        for page in 1..=100 {
            let mut url = self.repository_url(branches, "branches")?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let batch: Vec<PublishedBranch> = self.get(url).await?;
            let last = batch.len() < 100;
            heads.extend(
                batch
                    .into_iter()
                    .map(|branch| (branch.name, branch.commit.sha)),
            );
            if last {
                return Ok(heads);
            }
        }
        Err(ForgeError::Incomplete)
    }

    /// Verify ancestry when the remote tip is absent from the local object store.
    ///
    /// # Errors
    /// Returns an error if the forge cannot compare the commits.
    pub async fn contains(
        &self,
        branches: &Branches,
        ancestor: &Head,
        tip: &Head,
    ) -> Result<bool, ForgeError> {
        self.compare(None, branches, ancestor, tip).await
    }

    /// A cached proof needs no account turn. A cache miss checks again inside
    /// the turn, which serializes comparisons and publishes successful proofs.
    async fn compare(
        &self,
        account: Option<&mut Account>,
        branches: &Branches,
        ancestor: &Head,
        tip: &Head,
    ) -> Result<bool, ForgeError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Relation {
            Ahead,
            Behind,
            Diverged,
            Identical,
        }
        #[derive(Deserialize)]
        struct Comparison {
            status: Relation,
        }
        let url = self.repository_url(branches, &format!("compare/{ancestor}...{tip}"))?;
        let mut turn;
        let account = if let Some(account) = account {
            account
        } else {
            if self.ancestors.lock().await.contains(&url) {
                return Ok(true);
            }
            turn = self.account.lock().await;
            &mut turn
        };
        if self.ancestors.lock().await.contains(&url) {
            return Ok(true);
        }
        let comparison: Comparison = self.get_in(account, url.clone()).await?;
        let contains = matches!(comparison.status, Relation::Ahead | Relation::Identical);
        if contains {
            let mut facts = self.ancestors.lock().await;
            if facts.len() == 256 {
                facts.pop_front();
            }
            facts.push_back(url);
        }
        Ok(contains)
    }

    fn repository_url(&self, branches: &Branches, path: &str) -> Result<Url, ForgeError> {
        Url::parse(&format!(
            "{}/repos/{}/{}/{path}",
            self.origin, branches.repository.owner, branches.repository.name
        ))
        .map_err(|_| ForgeError::Incomplete)
    }

    /// Read PR identity, current head, check state and any merge commit.
    ///
    /// # Errors
    /// Returns an error when evidence is unreadable, incomplete, or bound to
    /// another branch, repository or head. The engine treats errors as unknown.
    pub async fn observe(&self, target: &PullTarget) -> Result<Forge, ForgeError> {
        self.observe_with_base(target).await.map(|(forge, _)| forge)
    }

    /// Read the PR observation paired with the base tip from the same REST response.
    ///
    /// # Errors
    /// Returns the same evidence and transport errors as [`Self::observe`].
    pub async fn observe_with_base(
        &self,
        target: &PullTarget,
    ) -> Result<(Forge, Head), ForgeError> {
        let pull = self.pull(target).await?;
        let base = pull.base.sha.clone();
        Ok((self.observe_pull(target, pull, false).await?, base))
    }

    /// Read the check rollup for a task due to merge (required checks, or all
    /// reported checks when none are marked required).
    ///
    /// # Errors
    /// Returns the same evidence and transport errors as [`Self::observe`].
    pub async fn observe_for_merge(&self, target: &PullTarget) -> Result<Forge, ForgeError> {
        self.observe_merge_with_base(target)
            .await
            .map(|(forge, _)| forge)
    }

    /// Read the merge observation paired with its verified REST base tip.
    /// # Errors
    /// Returns the same evidence and transport errors as [`Self::observe`].
    pub async fn observe_merge_with_base(
        &self,
        target: &PullTarget,
    ) -> Result<(Forge, Head), ForgeError> {
        let pull = self.pull(target).await?;
        let base = pull.base.sha.clone();
        Ok((self.observe_pull(target, pull, true).await?, base))
    }

    async fn observe_pull(
        &self,
        target: &PullTarget,
        pull: Pull,
        merge: bool,
    ) -> Result<Forge, ForgeError> {
        let pull = self.confirm_merge_commit(target, pull).await?;
        let checks = if !pull.merged && pull.state == PullState::Open {
            self.observe_open_checks(None, target, &pull, merge).await?
        } else {
            CheckState::Unknown
        };
        pull.forge(checks)
    }

    async fn observe_open_checks(
        &self,
        account: Option<&mut Account>,
        target: &PullTarget,
        pull: &Pull,
        merge: bool,
    ) -> Result<CheckState, ForgeError> {
        match self.observe_checks(account, target, pull, merge).await {
            Ok(checks) => Ok(checks),
            Err(
                ForgeError::Http(_)
                | ForgeError::Status(_)
                | ForgeError::Decode { .. }
                | ForgeError::Oversize,
            ) => Ok(CheckState::Unknown),
            Err(error) => Err(error),
        }
    }

    async fn observe_checks(
        &self,
        mut account: Option<&mut Account>,
        target: &PullTarget,
        pull: &Pull,
        merge: bool,
    ) -> Result<CheckState, ForgeError> {
        let page = self
            .query_pull(account.as_deref_mut(), target, CHECKS_QUERY, merge, None)
            .await?;
        let Some(mut checks) =
            page.checks(&pull.head.sha, &target.branches.base, &pull.base.sha, merge)?
        else {
            return Ok(CheckState::Unknown);
        };
        let mut cursors = std::collections::BTreeSet::new();
        while let Some(cursor) = checks.next_cursor() {
            if cursors.len() + 1 >= MAX_CHECK_PAGES || !cursors.insert(cursor.to_owned()) {
                return Ok(CheckState::Unknown);
            }
            let page = self
                .query_pull(
                    account.as_deref_mut(),
                    target,
                    CHECKS_QUERY,
                    true,
                    Some(cursor),
                )
                .await?;
            let Some(next) =
                page.checks(&pull.head.sha, &target.branches.base, &pull.base.sha, true)?
            else {
                return Ok(CheckState::Unknown);
            };
            if !checks.append(next) {
                return Ok(CheckState::Unknown);
            }
        }
        if merge {
            self.observe_runner_shortages(account, target, &pull.head.sha, &mut checks)
                .await;
        }
        Ok(checks.state(merge))
    }

    async fn confirm_merge_commit(
        &self,
        target: &PullTarget,
        mut pull: Pull,
    ) -> Result<Pull, ForgeError> {
        if pull.merged && pull.state == PullState::Closed && pull.merge_commit_sha.is_none() {
            pull.merge_commit_sha = Some(
                self.query_pull(None, target, MERGE_COMMIT_QUERY, false, None)
                    .await?
                    .merge_commit(&pull.head.sha, &target.branches.base)?,
            );
        }
        Ok(pull)
    }

    async fn query_pull(
        &self,
        account: Option<&mut Account>,
        target: &PullTarget,
        query: &str,
        named_checks: bool,
        after: Option<&str>,
    ) -> Result<GraphReply, ForgeError> {
        let mut variables = json!({
            "owner": target.branches.repository.owner,
            "repo": target.branches.repository.name,
            "number": target.number,
        });
        if query == CHECKS_QUERY {
            variables["namedChecks"] = json!(named_checks);
            variables["after"] = json!(after);
        }
        match account {
            Some(account) => self.graph_in(account, query, variables).await,
            None => self.graph(query, variables).await,
        }
    }

    async fn graph(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<GraphReply, ForgeError> {
        let mut account = self.turn(false).await?;
        self.graph_in(&mut account, query, variables).await
    }

    async fn graph_in(
        &self,
        account: &mut Account,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<GraphReply, ForgeError> {
        let request = self
            .client
            .post(format!("{}/graphql", self.origin))
            .json(&json!({"query":query, "variables":variables}));
        self.exchange(account, request, NOT_A_WRITE, |status, bytes, deadline| {
            require_success(status)?;
            let graph: GraphReply = decode_json(bytes)?;
            if graph.secondary_limited() || graph.rate_limited() {
                return Err(ForgeError::Deferred { until: deadline });
            }
            Ok(graph)
        })
        .await
    }

    /// Read the base to pin when admitting an existing PR in this repository.
    ///
    /// # Errors
    /// Returns an error if GitHub cannot verify the base of the named PR.
    pub async fn review_entry_base(
        &self,
        repository: &str,
        url: &str,
    ) -> Result<String, ForgeError> {
        let repository = Repository::parse(repository)?;
        let number = repository.pull_number(url)?;
        let mut account = self.turn(false).await?;
        let pull = self.read_pull(&mut account, &repository, number).await?;
        if pull.base.branch.trim().is_empty() {
            return Err(ForgeError::Incomplete);
        }
        Ok(pull.base.branch)
    }

    /// Observe whether a pull request named as a base-branch fix is open, merged, or closed.
    ///
    /// # Errors
    /// Returns an error if the URL is not a pull request in this repository or GitHub cannot be read.
    pub async fn observe_fix_pull(
        &self,
        repository: &str,
        url: &str,
    ) -> Result<FixPullState, ForgeError> {
        let repository = Repository::parse(repository)?;
        let number = repository.pull_number(url)?;
        let mut account = self.turn(false).await?;
        let pull = self.read_pull(&mut account, &repository, number).await?;
        if pull.merged {
            Ok(FixPullState::Merged)
        } else if pull.state == PullState::Open {
            Ok(FixPullState::Open)
        } else {
            Ok(FixPullState::Closed)
        }
    }

    /// Read the author of the open pull request at the recorded head.
    ///
    /// # Errors
    /// Returns an error when GitHub cannot verify the pull request identity.
    pub async fn review_entry_author(
        &self,
        target: &PullTarget,
        head: &Head,
    ) -> Result<Option<String>, ForgeError> {
        let pull = self.pull(target).await?;
        Ok((pull.state == PullState::Open
            && !pull.merged
            && pull.head.sha == *head
            && target.branches.repository.matches_ref(&pull.head))
        .then(|| pull.user.map(|user| user.login))
        .flatten())
    }

    /// Read the pull request's commit messages up to the recorded head, or
    /// nothing when the pull request no longer lists that head.
    ///
    /// # Errors
    /// Returns an error if GitHub cannot list the commits.
    pub async fn review_entry_messages(
        &self,
        target: &PullTarget,
        head: &Head,
    ) -> Result<Option<Vec<String>>, ForgeError> {
        #[derive(Deserialize)]
        struct Listed {
            sha: Head,
            commit: Message,
        }
        #[derive(Deserialize)]
        struct Message {
            message: String,
        }
        let path = target.branches.repository.pull_path(target.number);
        let mut messages = Vec::new();
        // GitHub lists at most 250 commits of a pull request, oldest first.
        for page in 1..=3 {
            let url = format!("{}/{path}/commits?per_page=100&page={page}", self.origin);
            let batch: Vec<Listed> = self.get(url).await?;
            let last = batch.len() < 100;
            for listed in batch {
                messages.push(listed.commit.message);
                if listed.sha == *head {
                    return Ok(Some(messages));
                }
            }
            if last {
                break;
            }
        }
        Ok(None)
    }

    async fn pull(&self, target: &PullTarget) -> Result<Pull, ForgeError> {
        let mut account = self.turn(false).await?;
        self.pull_in(&mut account, target).await
    }

    async fn pull_in(
        &self,
        account: &mut Account,
        target: &PullTarget,
    ) -> Result<Pull, ForgeError> {
        let pull = self
            .read_pull(account, &target.branches.repository, target.number)
            .await?;
        target.verify(&pull)?;
        Ok(pull)
    }

    async fn read_pull(
        &self,
        account: &mut Account,
        repository: &Repository,
        number: i32,
    ) -> Result<Pull, ForgeError> {
        let url = format!("{}/{}", self.origin, repository.pull_path(number));
        let pull: Pull = self.get_in(account, url).await?;
        if pull.number != number
            || repository.pull_number(&pull.html_url)? != number
            || !repository.matches_ref(&pull.base)
        {
            return Err(ForgeError::Identity);
        }
        Ok(pull)
    }

    /// Verify a worker's first publication on the expected branch and head.
    ///
    /// # Errors
    /// Returns an error when the forge cannot verify the pull request identity.
    pub async fn open_reviewable(
        &self,
        target: &PullTarget,
        head: &Head,
    ) -> Result<bool, ForgeError> {
        let pull = self.pull(target).await?;
        Ok(!pull.merged
            && pull.state == wire::PullState::Open
            && pull.draft == Some(false)
            && pull.head.sha == *head)
    }

    /// Read the current description when the verified PR is open at this head.
    ///
    /// # Errors
    /// Returns an error when GitHub cannot verify the pull request identity.
    pub async fn open_description(
        &self,
        target: &PullTarget,
        head: &Head,
    ) -> Result<Option<String>, ForgeError> {
        let pull = self.pull(target).await?;
        Ok(
            (pull.state == PullState::Open && !pull.merged && pull.head.sha == *head)
                .then_some(pull.body)
                .flatten(),
        )
    }

    /// Request a rerun of failed jobs for a GitHub Actions workflow run on this
    /// pull request's repository. `admit` is awaited immediately before the POST
    /// leaves, after the account wait and write pacing; `false` withholds it.
    pub async fn rerun_failed_jobs<Admission: Future<Output = bool>>(
        &self,
        target: &PullTarget,
        workflow_run_id: u64,
        admit: impl FnOnce() -> Admission,
    ) -> RerunWrite {
        let Ok(url) = self.repository_url(
            &target.branches,
            &format!("actions/runs/{workflow_run_id}/rerun-failed-jobs"),
        ) else {
            return RerunWrite::Unknown;
        };
        let request = self.client.post(url).json(&json!({}));
        let reply = self.request(request, Some(admit()), raw_success).await;
        classify_rerun(&reply)
    }

    /// Recheck the merge decision against fresh GitHub facts, submit its exact
    /// SHA once. Return positive receipts before starting their follow-up read.
    /// The target, base and gating checks are read again in the PUT's own
    /// account turn, after the account wait and write pacing. `admit` receives
    /// that base tip and is awaited immediately before the PUT leaves; `false`
    /// withholds it.
    ///
    /// # Errors
    /// Returns an error if the preflight cannot verify the target.
    pub async fn merge<Admission: Future<Output = bool>>(
        &self,
        task: &Task,
        target: &PullTarget,
        require_up_to_date_base: bool,
        admit: impl FnOnce(Head) -> Admission,
    ) -> Result<MergeAttempt, ForgeError> {
        if !target
            .branches
            .repository
            .matches_full_name(&task.identity().repository)
            || target.branches.base != task.identity().base
            || task
                .pull_request()
                .and_then(|pr| target.branches.target(&pr.url).ok())
                .as_ref()
                != Some(target)
        {
            return Err(ForgeError::Identity);
        }
        let pull = self.pull(target).await?;
        let base = pull.base.sha.clone();
        let observation = Observation {
            forge: Observed::Known(self.observe_pull(target, pull, true).await?),
            host: Observed::Unknown,
            workspace: Observed::Unknown,
        };
        let Action::Merge { head } = decide(task, &observation) else {
            let Observed::Known(forge) = observation.forge else {
                return Err(ForgeError::Incomplete);
            };
            return Ok(MergeAttempt::skipped(base, Ok(forge)));
        };
        // GitHub's PUT compares the supplied head SHA only. Read the target and
        // base once the account wait and write pacing are over, and keep that
        // turn through the PUT. The readback verifies the base again.
        let mut account = self.turn(true).await?;
        let latest = self.pull_in(&mut account, target).await?;
        let latest_base = latest.base.sha.clone();
        if latest.head.sha != head || latest.merged || latest.state != PullState::Open {
            // The merge commit lookup takes its own turn.
            drop(account);
            let observed = self
                .confirm_merge_commit(target, latest)
                .await
                .and_then(|pull| pull.forge(CheckState::Unknown));
            return Ok(MergeAttempt::skipped(latest_base, observed));
        }
        let mut current = latest_base == base;
        if current && require_up_to_date_base {
            current = self
                .compare(Some(&mut account), &target.branches, &base, &head)
                .await?;
        }
        if !current {
            // Preflight already observed passing checks at this exact head.
            return Ok(MergeAttempt::skipped(
                latest_base,
                latest.forge(CheckState::BaseMoved),
            ));
        }
        let checks = self
            .observe_open_checks(Some(&mut account), target, &latest, true)
            .await?;
        let rechecked = Observation {
            forge: Observed::Known(latest.forge(checks)?),
            host: Observed::Unknown,
            workspace: Observed::Unknown,
        };
        if !matches!(decide(task, &rechecked), Action::Merge { head: current } if current == head) {
            let Observed::Known(forge) = rechecked.forge else {
                return Err(ForgeError::Incomplete);
            };
            return Ok(MergeAttempt::skipped(latest_base, Ok(forge)));
        }
        let url = format!("{}/{}/merge", self.origin, target.path());
        let request = self
            .client
            .put(url)
            .json(&json!({ "sha": head, "merge_method": "merge" }));
        let admission = async { admit(base.clone()).await };
        let reply = self
            .exchange(&mut account, request, Some(admission), raw_success)
            .await;
        drop(account);
        let write = classify_write(reply);
        let readback = match write {
            MergeWrite::Deferred { until } => {
                MergeReadback::Ready(Err(ForgeError::Deferred { until }))
            }
            MergeWrite::Withheld => MergeReadback::Ready(Err(ForgeError::Withheld)),
            MergeWrite::Merged { .. } => MergeReadback::Pending(target.clone()),
            _ => MergeReadback::Ready(self.merge_readback(target, &head, &base, &write).await),
        };
        Ok(MergeAttempt {
            write,
            skipped_base: None,
            readback,
        })
    }

    async fn merge_readback(
        &self,
        target: &PullTarget,
        head: &Head,
        base: &Head,
        write: &MergeWrite,
    ) -> Result<Forge, ForgeError> {
        let pull = self.pull(target).await?;
        let base_moved = pull.base.sha != *base;
        let mut observed = self.observe_pull(target, pull, true).await?;
        if let Forge::Open { pr, checks } = &mut observed
            && pr.head == *head
        {
            if matches!(write, MergeWrite::Refused { .. } | MergeWrite::HeadMismatch)
                && base_moved
                && *checks != CheckState::Conflict
            {
                *checks = base_moved_state(checks);
            }
            if *write == MergeWrite::HeadMismatch
                && !matches!(
                    checks,
                    CheckState::Conflict
                        | CheckState::BaseMoved
                        | CheckState::BaseMovedWithUnreadyChecks
                )
            {
                return Err(ForgeError::HeadNotRefreshed);
            }
        }
        Ok(observed)
    }
}

fn base_moved_state(checks: &CheckState) -> CheckState {
    if matches!(checks, CheckState::Ready | CheckState::BaseMoved) {
        CheckState::BaseMoved
    } else {
        CheckState::BaseMovedWithUnreadyChecks
    }
}

fn classify_rerun(reply: &Result<(StatusCode, Vec<u8>), ForgeError>) -> RerunWrite {
    match reply {
        Ok((status, _)) if status.is_success() => RerunWrite::Queued,
        Err(ForgeError::Deferred { until }) => RerunWrite::Deferred { until: *until },
        Err(ForgeError::Withheld) => RerunWrite::Withheld,
        Err(ForgeError::Status(status))
            if status.is_client_error() && *status != StatusCode::REQUEST_TIMEOUT =>
        {
            RerunWrite::Refused { status: *status }
        }
        _ => RerunWrite::Unknown,
    }
}

fn classify_write(reply: Result<(StatusCode, Vec<u8>), ForgeError>) -> MergeWrite {
    #[derive(Deserialize)]
    struct Receipt {
        merged: bool,
        #[serde(deserialize_with = "Deserialize::deserialize")]
        sha: Option<Head>,
    }

    match reply {
        Ok((StatusCode::OK, bytes)) => match decode_json::<Receipt>(&bytes) {
            Ok(Receipt {
                merged: true,
                sha: Some(commit),
            }) => MergeWrite::Merged { commit },
            _ => MergeWrite::Unknown,
        },
        Err(ForgeError::Deferred { until }) => MergeWrite::Deferred { until },
        Err(ForgeError::Withheld) => MergeWrite::Withheld,
        Err(ForgeError::Status(StatusCode::CONFLICT)) => MergeWrite::HeadMismatch,
        Err(ForgeError::Status(status))
            if status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT =>
        {
            MergeWrite::Refused { status }
        }
        _ => MergeWrite::Unknown,
    }
}

fn deadline_hint(headers: &HeaderMap, now: SystemTime, exhausted: bool) -> Option<SystemTime> {
    let after = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .parse::<u64>()
                .ok()
                .and_then(|seconds| now.checked_add(Duration::from_secs(seconds)))
                .or_else(|| httpdate::parse_http_date(value).ok())
        });
    let reset = headers
        .get("x-ratelimit-reset")
        .filter(|_| exhausted)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)));
    after
        .into_iter()
        .chain(reset)
        .max()
        .filter(|time| *time >= now)
}

type SharedAccount = Arc<Mutex<Account>>;

const NOT_A_WRITE: Option<std::future::Ready<bool>> = None;

#[derive(Default)]
struct Account {
    until: Option<SystemTime>,
    next_write: Option<tokio::time::Instant>,
    reads: VecDeque<Representation>,
}

struct Representation {
    url: Url,
    auth: HeaderValue,
    tag: HeaderValue,
    bytes: Vec<u8>,
}

impl GitHub {
    async fn get<T: DeserializeOwned>(&self, url: impl IntoUrl) -> Result<T, ForgeError> {
        let mut account = self.turn(false).await?;
        self.get_in(&mut account, url).await
    }

    async fn get_in<T: DeserializeOwned>(
        &self,
        account: &mut Account,
        url: impl IntoUrl,
    ) -> Result<T, ForgeError> {
        let request = self.client.get(url);
        self.exchange(account, request, NOT_A_WRITE, |status, bytes, _| {
            require_success(status)?;
            decode_json(bytes)
        })
        .await
    }

    /// Serialize one account's traffic. `write` marks a paced write and holds
    /// its admission.
    async fn request<T>(
        &self,
        request: RequestBuilder,
        write: Option<impl Future<Output = bool>>,
        parse: impl FnOnce(StatusCode, &[u8], SystemTime) -> Result<T, ForgeError>,
    ) -> Result<T, ForgeError> {
        let mut account = self.turn(write.is_some()).await?;
        self.exchange(&mut account, request, write, parse).await
    }

    /// Wait for the account, and for write pacing when the turn will write.
    async fn turn(&self, write: bool) -> Result<MutexGuard<'_, Account>, ForgeError> {
        let state = self.account.lock().await;
        state.check_deferral()?;
        if write && let Some(next) = state.next_write {
            tokio::time::sleep_until(next).await;
        }
        Ok(state)
    }

    /// Send one request within a held account turn.
    async fn exchange<T>(
        &self,
        state: &mut Account,
        request: RequestBuilder,
        write: Option<impl Future<Output = bool>>,
        parse: impl FnOnce(StatusCode, &[u8], SystemTime) -> Result<T, ForgeError>,
    ) -> Result<T, ForgeError> {
        let mut request = request.header(AUTHORIZATION, self.auth.clone()).build()?;
        // An earlier reply in this turn may have deferred the account.
        state.check_deferral()?;
        let url = request.url().clone();
        let get = request.method() == reqwest::Method::GET;
        let cached = if get {
            state
                .reads
                .iter()
                .position(|entry| entry.url == url && entry.auth == self.auth)
        } else {
            None
        };
        if let Some(index) = cached {
            request
                .headers_mut()
                .insert(IF_NONE_MATCH, state.reads[index].tag.clone());
        }
        let written = write.is_some();
        // The last await before egress, so nothing queues behind the decision.
        if let Some(admit) = write {
            if !admit.await {
                return Err(ForgeError::Withheld);
            }
            state.next_write = Some(tokio::time::Instant::now() + self.write_pacing);
        }
        let response = self.client.execute(request).await?;
        let reply = state.receive(response).await;
        if written {
            state.next_write = Some(tokio::time::Instant::now() + self.write_pacing);
        }
        let Reply {
            status,
            tag,
            bytes,
            deadline,
        } = reply?;
        if status == StatusCode::NOT_MODIFIED {
            let index = cached.ok_or(ForgeError::Incomplete)?;
            return parse(StatusCode::OK, &state.reads[index].bytes, deadline);
        }
        if let Some(index) = cached {
            state.reads.remove(index);
        }
        let result = parse(status, &bytes, deadline);
        if let Err(ForgeError::Deferred { until }) = &result {
            state.until = Some(*until);
        }
        if result.is_ok()
            && get
            && let Some(tag) = tag
        {
            // At most 16 bounded bodies per account, shared across tasks and pages.
            if state.reads.len() == 16 {
                state.reads.pop_front();
            }
            state.reads.push_back(Representation {
                url,
                auth: self.auth.clone(),
                tag,
                bytes,
            });
        }
        result
    }
}

struct Reply {
    status: StatusCode,
    tag: Option<HeaderValue>,
    bytes: Vec<u8>,
    deadline: SystemTime,
}

impl Account {
    fn check_deferral(&self) -> Result<(), ForgeError> {
        match self.until {
            Some(until) if until > SystemTime::now() => Err(ForgeError::Deferred { until }),
            _ => Ok(()),
        }
    }

    async fn receive(&mut self, response: Response) -> Result<Reply, ForgeError> {
        let status = response.status();
        let headers = response.headers();
        let now = SystemTime::now();
        let exhausted = headers
            .get("x-ratelimit-remaining")
            .is_some_and(|value| value == "0");
        let deadline =
            deadline_hint(headers, now, exhausted).unwrap_or_else(|| now + Duration::from_mins(1));
        let retry = headers.contains_key(RETRY_AFTER);
        let quota_status = matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::FORBIDDEN
        );
        let limited =
            status == StatusCode::TOO_MANY_REQUESTS || (quota_status && (exhausted || retry));
        if exhausted || retry || limited {
            self.until = Some(deadline);
        }
        let tag = headers.get(ETAG).cloned();
        let received = response_bytes(response).await;
        if limited || (quota_status && received.as_ref().is_ok_and(|bytes| secondary_limit(bytes)))
        {
            self.until = Some(deadline);
            return Err(ForgeError::Deferred { until: deadline });
        }
        // A rejected request still has an HTTP status if its body is unreadable.
        let bytes = if status.is_client_error() || status.is_server_error() {
            received.unwrap_or_default()
        } else {
            received?
        };
        Ok(Reply {
            status,
            tag,
            bytes,
            deadline,
        })
    }
}

fn require_success(status: StatusCode) -> Result<(), ForgeError> {
    if status.is_success() {
        Ok(())
    } else {
        Err(ForgeError::Status(status))
    }
}

fn raw_success(
    status: StatusCode,
    bytes: &[u8],
    _: SystemTime,
) -> Result<(StatusCode, Vec<u8>), ForgeError> {
    require_success(status)?;
    Ok((status, bytes.to_vec()))
}

fn secondary_limit(bytes: &[u8]) -> bool {
    serde_json::from_slice::<GraphReply>(bytes).is_ok_and(|body| body.secondary_limited())
}

async fn response_bytes(mut response: Response) -> Result<Vec<u8>, ForgeError> {
    let mut data = Vec::new();
    while let Some(bytes) = response.chunk().await? {
        if data.len() + bytes.len() > BODY_LIMIT {
            return Err(ForgeError::Oversize);
        }
        data.extend_from_slice(&bytes);
    }
    Ok(data)
}

fn decode_json<T: DeserializeOwned>(data: &[u8]) -> Result<T, ForgeError> {
    serde_json::from_slice(data).map_err(|error| {
        if error.is_data() {
            ForgeError::Incomplete
        } else {
            ForgeError::Decode {
                category: error.classify(),
                line: error.line(),
                column: error.column(),
            }
        }
    })
}

#[cfg(test)]
mod tests;
