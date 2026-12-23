use std::{num::NonZeroU64, time::SystemTime};

use nucleus_core::{
    Action, Forge, Head, Observation, Observed, Phase, PullRequest, Report, Review, Verdict,
    WaitReason, Workspace,
};
use nucleus_forge::{ForgeError, GitHub, PullTarget, ReviewBinding, ReviewError, ReviewWrite};
use nucleus_store::{
    DispatchMode, GITHUB_HOST, ReviewIntent, ReviewPublication, ReviewPublicationOutcome,
    StoreError, TaskRow,
};
use sha2::{Digest, Sha256};

use crate::{
    Service, ServiceError, State, WaitDetail, event, github_accounts::ReviewerCredential,
    pass::ReconcileEvidence, project::ProjectRoute,
};

// Give GitHub time to expose a review whose POST reply was lost.
const REVIEW_GRACE_MS: i64 = 30_000;
const FINAL_RETRY_DELAY_MS: i64 = 10 * 60_000;

#[derive(Debug, thiserror::Error)]
pub enum PublicationBlock {
    #[error("{}", PublicationBlock::AccessRefused.wait_cause())]
    AccessRefused,
    #[error("{}", PublicationBlock::Refused.wait_cause())]
    Refused,
    #[error("{}", PublicationBlock::AttemptsExhausted.wait_cause())]
    AttemptsExhausted,
}

impl PublicationBlock {
    fn wait_cause(&self) -> &'static str {
        match self {
            Self::AccessRefused => {
                "GitHub refused access to publish the review. Check repository access for the reviewer account, then use Move to review."
            }
            Self::Refused => {
                "GitHub refused the review. Inspect the pull request, then use Move to review."
            }
            Self::AttemptsExhausted => {
                "GitHub has not confirmed the review after three attempts. Inspect the pull request, then use Move to review."
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PublicationError {
    #[error("Choose a reviewer account different from the pull request author.")]
    SameAuthor,
    #[error("Check the reviewer account in Settings, then hold and release the task to retry.")]
    AccountUnavailable,
    #[error("{}", PublicationBlock::AccessRefused.wait_cause())]
    AccessRefused,
    #[error("{}", PublicationBlock::Refused.wait_cause())]
    Refused,
    #[error(
        "The recorded GitHub review could not be verified. Inspect the pull request, then use Move to review if another review is needed."
    )]
    Unverified,
    #[error("Review delivery is unconfirmed. Checking GitHub for the original review.")]
    UnknownDelivery,
    #[error("{}", PublicationBlock::AttemptsExhausted.wait_cause())]
    AttemptsExhausted,
    #[error("{error} Last review POST to {pull_url}: {response}")]
    Blocked {
        error: PublicationBlock,
        pull_url: String,
        response: String,
    },
    #[error("The reviewed commit is no longer the open pull request head.")]
    StaleHead,
}

impl PublicationError {
    pub(super) fn wait(&self) -> (WaitReason, WaitDetail) {
        let blocked = |cause: &str| {
            (
                WaitReason::ReviewPublicationBlocked,
                WaitDetail::Blocked(cause.to_owned()),
            )
        };
        match self {
            Self::SameAuthor => blocked(
                "Select a reviewer account different from the pull request author, then hold and release the task.",
            ),
            Self::AccountUnavailable => {
                blocked("Check the reviewer account in Settings, then hold and release the task.")
            }
            Self::AccessRefused => blocked(PublicationBlock::AccessRefused.wait_cause()),
            Self::Blocked {
                error,
                pull_url,
                response,
            } => blocked(&format!(
                "{} Last review POST to {pull_url}: {response}",
                error.wait_cause()
            )),
            Self::Refused => blocked(PublicationBlock::Refused.wait_cause()),
            Self::Unverified => blocked(
                "The recorded review could not be verified. Inspect the pull request, then use Move to review if needed.",
            ),
            Self::AttemptsExhausted => blocked(PublicationBlock::AttemptsExhausted.wait_cause()),
            Self::UnknownDelivery => (
                WaitReason::ForgeUnknown,
                WaitDetail::ConfirmingDelivery("Checking GitHub for the original review."),
            ),
            Self::StaleHead => (
                WaitReason::ForgeUnknown,
                WaitDetail::Observation("Checking the current pull request head."),
            ),
        }
    }
}

impl From<ReviewError> for ServiceError {
    fn from(error: ReviewError) -> Self {
        match error {
            ReviewError::SameAuthor => PublicationError::SameAuthor.into(),
            ReviewError::StaleHead => PublicationError::StaleHead.into(),
            ReviewError::Mismatched => PublicationError::Unverified.into(),
            ReviewError::Forge(error) => error.into(),
        }
    }
}

struct ReviewBody {
    marker: String,
    text: String,
    digest: String,
}

/// Local authority for the forge evidence gathered during this pass.
pub(super) struct ReviewGate<'a> {
    pub(super) row: &'a TaskRow,
    pub(super) route: &'a ProjectRoute,
    pub(super) planner_epoch: u64,
}

impl ReviewGate<'_> {
    fn task_id(&self) -> &str {
        &self.row.task.identity().id
    }

    pub(super) fn check(&self, service: &Service, state: &State) -> Result<(), ServiceError> {
        let route = service.resolve_project(state, self.row.task.identity());
        if state.planner_authority_epoch != self.planner_epoch
            || !route.is_ok_and(|route| route == *self.route)
            || state.store.row(self.task_id())?.as_ref() != Some(self.row)
        {
            return Err(StoreError::StaleTask.into());
        }
        Ok(())
    }
}

struct ReviewInput<'a> {
    instance: &'a str,
    pull: &'a PullRequest,
    decision: Review,
    body: ReviewBody,
}

impl ReviewInput<'_> {
    fn intent(&self, author: NonZeroU64, pull_author: NonZeroU64) -> ReviewIntent {
        ReviewIntent {
            instance: self.instance.into(),
            pull_url: self.pull.url.clone(),
            head: self.pull.head.clone(),
            decision: self.decision,
            author,
            pull_author,
            body_digest: self.body.digest.clone(),
        }
    }

    fn matches(&self, intent: &ReviewIntent) -> bool {
        self.instance == intent.instance
            && self.pull.url == intent.pull_url
            && self.pull.head == intent.head
            && self.decision == intent.decision
            && self.body.digest == intent.body_digest
    }
}

impl Service {
    pub(super) async fn apply_reviewer_transition(
        &self,
        gate: &ReviewGate<'_>,
        target: &PullTarget,
        observation: &Observation,
        action: Action,
        base: Option<&Head>,
    ) -> Result<Action, ServiceError> {
        self.apply_reviewer_transition_inner(gate, target, observation, action, base)
            .await
            .map_err(|error| match error {
                ServiceError::Forge(ForgeError::Deferred { until }) => {
                    ServiceError::ReviewTransitionDeferred { until }
                }
                other => other,
            })
    }

    async fn apply_reviewer_transition_inner(
        &self,
        gate: &ReviewGate<'_>,
        target: &PullTarget,
        observation: &Observation,
        action: Action,
        base: Option<&Head>,
    ) -> Result<Action, ServiceError> {
        let row = gate.row;
        let task = &row.task;
        let Some(run) = task.run() else {
            return self.apply(row, observation, action).await;
        };
        let Some(Report::Review {
            head,
            decision,
            summary,
            finding_titles,
            ..
        }) = run.report()
        else {
            return self.apply(row, observation, action).await;
        };
        let Observed::Known(Forge::Open { pr, .. } | Forge::Merged { pr, .. }) = &observation.forge
        else {
            return self.apply(row, observation, action).await;
        };
        if pr.head != *head {
            return self.apply(row, observation, action).await;
        }
        let _fence = self.effect(row).await?;
        let id = &task.identity().id;
        let request = ReviewInput {
            instance: &run.launch().instance,
            pull: pr,
            decision: *decision,
            body: review_body(&run.launch().instance, summary, finding_titles),
        };
        let publication = self
            .state
            .lock()
            .await
            .store
            .review_publication(id, request.instance)?;
        if publication
            .as_ref()
            .is_some_and(|record| !request.matches(&record.intent))
        {
            return Err(PublicationError::Unverified.into());
        }

        if matches!(observation.forge, Observed::Known(Forge::Merged { .. })) {
            if request.decision == Review::Approve
                && let Some(record) = publication
            {
                match self
                    .reconcile_review(id, target, &record, &request.body)
                    .await
                {
                    Ok(true) => {
                        return self
                            .apply_published_review(gate, observation, action, base)
                            .await;
                    }
                    Ok(false) | Err(ServiceError::ReviewPublication(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            let mut updated = task.clone();
            let action = updated.reconcile_external_merge_without_pending_review(observation);
            let mut audit = if updated.phase() == Phase::Closing {
                let mut audit = event("phase_reconciled");
                crate::presentation::note_merge(&mut audit, &observation.forge);
                audit
            } else {
                event("question_asked")
            };
            if audit.detail.is_empty() {
                audit.detail = serde_json::json!({"reason": "The pending review has no verified GitHub publication."}).to_string();
            }
            let _projects = self.project_writes.read().await;
            self.save_with(row, updated, &audit, |state| {
                gate.check(self, state).map(|()| None)
            })
            .await?;
            return Ok(action);
        }

        if self
            .publish_review(gate, target, &request, publication.as_ref())
            .await?
        {
            self.apply_published_review(gate, observation, action, base)
                .await
        } else {
            Ok(Action::Wait(WaitReason::Stopping))
        }
    }

    async fn apply_published_review(
        &self,
        gate: &ReviewGate<'_>,
        observation: &Observation,
        action: Action,
        base: Option<&Head>,
    ) -> Result<Action, ServiceError> {
        let _projects = self.project_writes.read().await;
        self.apply_with_limit(
            gate.row,
            observation,
            action,
            None,
            base.map(ReconcileEvidence::ReviewBase),
            |state| gate.check(self, state),
        )
        .await
    }

    pub(super) async fn batch_pr_review(
        &self,
        gate: &ReviewGate<'_>,
        shard: &nucleus_store::batch::Execution,
        target: &PullTarget,
        pull: &PullRequest,
        workspace: &Observed<Workspace>,
    ) -> Result<Option<Action>, ServiceError> {
        let row = gate.row;
        let _fence = self.effect(row).await?;
        let (exceptions, approvals) = {
            let state = self.state.lock().await;
            let exceptions = state.store.shard_failed_count(shard)? > 0;
            let eligible = shard.reviewed_head.as_ref() == Some(&pull.head)
                && !state.store.batch_has_unapproved_items(shard)?;
            let approvals = eligible
                .then(|| state.store.batch_wave_approvals(shard))
                .transpose()?;
            (exceptions, approvals)
        };
        if let Some(action) = self
            .surface_batch_exceptions(row, shard, &pull.head, exceptions)
            .await?
        {
            return Ok(Some(action));
        }
        let Some((count, summaries)) = approvals.filter(|(count, _)| *count > 0) else {
            return Ok(None);
        };
        if *workspace != Observed::Known(Workspace::Clean(pull.head.clone())) {
            return Ok(None);
        }
        if self.dispatch_mode().await == DispatchMode::Stopped {
            return Ok(Some(Action::Wait(WaitReason::Stopping)));
        }
        if !self.forge.open_reviewable(target, &pull.head).await? {
            return Err(PublicationError::StaleHead.into());
        }
        let id = &shard.id;
        let instance = format!(
            "{id}-wave-approval-{}",
            digest(&format!("{}:{}", pull.url, pull.head))
        );
        let mut summary = format!(
            "Independent reviewers approved {count} waves through commit {}.",
            pull.head
        );
        if count > i64::try_from(summaries.len()).unwrap_or_default() {
            summary.push_str("\n\nMost recent wave verdicts");
        }
        for (wave, verdict) in summaries {
            use std::fmt::Write as _;
            let _ = write!(summary, "\n\nWave {wave} — {}", verdict.trim());
        }
        let request = ReviewInput {
            instance: &instance,
            pull,
            decision: Review::Approve,
            body: review_body(&instance, &summary, &[]),
        };
        let publication = self
            .state
            .lock()
            .await
            .store
            .review_publication(id, &instance)?;
        if publication
            .as_ref()
            .is_some_and(|record| !request.matches(&record.intent))
        {
            return Err(PublicationError::Unverified.into());
        }
        let verified = self
            .publish_review(gate, target, &request, publication.as_ref())
            .await
            .map_err(|error| match error {
                ServiceError::Forge(ForgeError::Deferred { until }) => {
                    ServiceError::ReviewTransitionDeferred { until }
                }
                other => other,
            })?;
        if !verified {
            return Ok(Some(Action::Wait(WaitReason::Stopping)));
        }
        let mut updated = row.task.clone();
        if !updated.apply_batch_approval(pull, instance, summary) {
            return Err(nucleus_store::StoreError::StaleTask.into());
        }
        let _projects = self.project_writes.read().await;
        self.save_with(
            row,
            updated,
            &event("batch_pr_approval_verified"),
            |state| gate.check(self, state).map(|()| None),
        )
        .await?;
        Ok(Some(Action::Advance(Phase::Merging)))
    }

    async fn publish_review(
        &self,
        gate: &ReviewGate<'_>,
        target: &PullTarget,
        request: &ReviewInput<'_>,
        publication: Option<&ReviewPublication>,
    ) -> Result<bool, ServiceError> {
        let id = gate.task_id();
        if let Some(record) = publication
            && self
                .reconcile_before_retry(id, target, record, &request.body)
                .await?
        {
            return Ok(true);
        }
        let Some(publication) = self
            .start_review(gate, target, request, publication)
            .await?
        else {
            return Ok(false);
        };
        if !self
            .reconcile_review(id, target, &publication, &request.body)
            .await?
        {
            return Err(PublicationError::UnknownDelivery.into());
        }
        Ok(true)
    }

    async fn reconcile_before_retry(
        &self,
        task: &str,
        target: &PullTarget,
        record: &ReviewPublication,
        body: &ReviewBody,
    ) -> Result<bool, ServiceError> {
        use ReviewPublicationOutcome::{
            Deferred, FinalAttemptDeferred, Pending, ResubmissionDeferred, Resubmitted,
        };

        if let Deferred(until) | ResubmissionDeferred(until) | FinalAttemptDeferred(until) =
            record.outcome
            && SystemTime::now() < until
        {
            return Err(ForgeError::Deferred { until }.into());
        }
        let age = event("review_publication")
            .at
            .saturating_sub(record.recorded_at);
        if self.reconcile_review(task, target, record, body).await? {
            return Ok(true);
        }
        match record.outcome {
            Deferred(_) | ResubmissionDeferred(_) | FinalAttemptDeferred(_) => Ok(false),
            Resubmitted if age >= FINAL_RETRY_DELAY_MS => Ok(false),
            Pending if age >= REVIEW_GRACE_MS => Ok(false),
            _ => Err(PublicationError::UnknownDelivery.into()),
        }
    }

    async fn start_review(
        &self,
        gate: &ReviewGate<'_>,
        target: &PullTarget,
        request: &ReviewInput<'_>,
        previous: Option<&ReviewPublication>,
    ) -> Result<Option<ReviewPublication>, ServiceError> {
        let task = gate.task_id();
        let (author, selected, reviewer_client) = self.authenticated_reviewer().await?;
        if previous.is_some_and(|record| record.intent.author != author) {
            return Err(PublicationError::AccountUnavailable.into());
        }
        let pull_author = self
            .forge
            .review_preflight(target, &request.pull.head, author, request.decision)
            .await?;
        let intent = request.intent(author, pull_author);
        if previous.is_some_and(|record| record.intent != intent) {
            return Err(PublicationError::Unverified.into());
        }
        let binding = binding(&intent);
        if let Some(review) = self
            .forge
            .find_review(target, &binding, &request.body.marker, &request.body.text)
            .await?
        {
            return self.adopt_review(gate, intent, previous, review.id).await;
        }
        let mut claim = Ok(None);
        let mut write = reviewer_client
            .as_ref()
            .unwrap_or(&self.forge)
            .submit_review(target, &binding, &request.body.text, async {
                claim = self
                    .admit_review_write(gate, |state| {
                        self.claim_publication(state, task, &intent, previous)
                    })
                    .await;
                matches!(&claim, Ok(Some(_)))
            })
            .await;
        let Some(publication) = claim? else {
            return match write {
                ReviewWrite::Deferred { until } => Err(ForgeError::Deferred { until }.into()),
                ReviewWrite::Withheld => Ok(None),
                _ => Err(PublicationError::UnknownDelivery.into()),
            };
        };
        let intent = &publication.intent;
        let claim = publication.outcome;
        if matches!(write, ReviewWrite::Http { status: 401, .. })
            && let Some(credential) = selected.as_ref()
        {
            match self
                .retry_unauthenticated_review(gate, target, intent, credential, &request.body.text)
                .await
            {
                Ok(Some(retried)) => write = retried,
                Ok(None) => {
                    return self.defer_refused_review(task, intent, claim).await;
                }
                Err(error @ ServiceError::Store(StoreError::StaleTask)) => {
                    self.record_review(task, intent, deferred(claim, SystemTime::now()))
                        .await?;
                    return Err(error);
                }
                Err(_) if self.dispatch_mode().await == DispatchMode::Stopped => {
                    return self.defer_refused_review(task, intent, claim).await;
                }
                Err(ServiceError::Forge(ForgeError::Deferred { until })) => {
                    write = ReviewWrite::Deferred { until };
                }
                Err(error) => {
                    self.record_review_response(
                        task,
                        intent,
                        ReviewPublicationOutcome::AccessRefused,
                        write_cause(&write).as_deref(),
                    )
                    .await?;
                    return Err(error);
                }
            }
        }
        if matches!(write, ReviewWrite::Http { status: 401, .. })
            && self.dispatch_mode().await == DispatchMode::Stopped
        {
            return self.defer_refused_review(task, intent, claim).await;
        }
        self.settle_review_write(task, publication, write).await
    }

    async fn settle_review_write(
        &self,
        task: &str,
        publication: ReviewPublication,
        write: ReviewWrite,
    ) -> Result<Option<ReviewPublication>, ServiceError> {
        let claim = publication.outcome;
        let resubmission = claim != ReviewPublicationOutcome::Pending;
        let intent = &publication.intent;
        let response = write_cause(&write);
        let acknowledged = matches!(&write, ReviewWrite::Verified(_));
        let outcome = match write {
            ReviewWrite::Verified(_) if resubmission => claim,
            ReviewWrite::Verified(review) => ReviewPublicationOutcome::Submitted(review.id),
            ReviewWrite::Http {
                status: 401 | 403 | 404,
                ..
            } => ReviewPublicationOutcome::AccessRefused,
            ReviewWrite::Http { status: 422, .. } => ReviewPublicationOutcome::Refused,
            ReviewWrite::Deferred { until } => {
                self.record_review(task, intent, deferred(claim, until))
                    .await?;
                return Err(ForgeError::Deferred { until }.into());
            }
            // Nothing was sent, so the same attempt is eligible again at once.
            ReviewWrite::Withheld => {
                self.record_review(task, intent, deferred(claim, SystemTime::now()))
                    .await?;
                return Ok(None);
            }
            ReviewWrite::Http { .. } | ReviewWrite::Unknown(_) => claim,
        };
        self.record_review_response(task, intent, outcome, response.as_deref())
            .await?;
        if !acknowledged && outcome == claim && claim != ReviewPublicationOutcome::FinalAttempt {
            return Err(PublicationError::UnknownDelivery.into());
        }
        Ok(Some(ReviewPublication {
            outcome,
            response,
            ..publication
        }))
    }

    async fn admit_review_write<T>(
        &self,
        gate: &ReviewGate<'_>,
        admit: impl FnOnce(&mut State) -> Result<T, ServiceError>,
    ) -> Result<Option<T>, ServiceError> {
        // This callback owns the account turn. A project reader may be waiting for
        // that turn, so back off if a writer has queued.
        let _projects = self
            .project_writes
            .try_read()
            .map_err(|_| StoreError::StaleTask)?;
        let mut state = self.state.lock().await;
        gate.check(self, &state)?;
        if state.dispatch_mode() == DispatchMode::Stopped {
            return Ok(None);
        }
        admit(&mut state).map(Some)
    }

    fn claim_publication(
        &self,
        state: &mut State,
        task: &str,
        intent: &ReviewIntent,
        previous: Option<&ReviewPublication>,
    ) -> Result<ReviewPublication, ServiceError> {
        let at = event("review_publication").at;
        self.storage.database().verify()?;
        let outcome = state
            .store
            .claim_review_publication(task, intent, previous, at)?
            .ok_or(PublicationError::UnknownDelivery)?;
        Ok(ReviewPublication {
            intent: intent.clone(),
            outcome,
            response: None,
            recorded_at: at,
        })
    }

    async fn adopt_review(
        &self,
        gate: &ReviewGate<'_>,
        intent: ReviewIntent,
        previous: Option<&ReviewPublication>,
        review: NonZeroU64,
    ) -> Result<Option<ReviewPublication>, ServiceError> {
        let _projects = self.project_writes.read().await;
        let mut state = self.state.lock().await;
        gate.check(self, &state)?;
        let task = gate.task_id();
        let publication = match previous {
            Some(record) => record.clone(),
            None if state.dispatch_mode() == DispatchMode::Stopped => return Ok(None),
            None => self.claim_publication(&mut state, task, &intent, None)?,
        };
        self.storage.database().verify()?;
        let outcome = ReviewPublicationOutcome::Verified(review);
        let at = event("review_publication").at;
        state
            .store
            .record_review_publication(task, &intent, outcome, None, at)?;
        Ok(Some(ReviewPublication {
            outcome,
            ..publication
        }))
    }

    async fn defer_refused_review(
        &self,
        task: &str,
        intent: &ReviewIntent,
        claim: ReviewPublicationOutcome,
    ) -> Result<Option<ReviewPublication>, ServiceError> {
        let outcome = match claim {
            ReviewPublicationOutcome::Resubmitted => ReviewPublicationOutcome::Pending,
            ReviewPublicationOutcome::FinalAttempt => {
                ReviewPublicationOutcome::FinalAttemptDeferred(SystemTime::now())
            }
            _ => return Ok(None),
        };
        self.record_review(task, intent, outcome).await?;
        Ok(None)
    }

    async fn authenticated_reviewer(
        &self,
    ) -> Result<(NonZeroU64, Option<ReviewerCredential>, Option<GitHub>), ServiceError> {
        let mut selected = self
            .github_accounts
            .reviewer_credential()
            .await
            .map_err(|_| PublicationError::AccountUnavailable)?;
        let mut reviewer_client = match &selected {
            Some(credential) => Some(self.reviewer_client(credential).await?),
            None => None,
        };
        let mut user = reviewer_client
            .as_ref()
            .unwrap_or(&self.forge)
            .authenticated_user()
            .await;
        if matches!(&user, Err(ForgeError::Status(status)) if status.as_u16() == 401)
            && let Some(credential) = selected.as_ref()
        {
            let refreshed = self.refresh_reviewer(credential).await?;
            let client = self.reviewer_client(&refreshed).await?;
            user = client.authenticated_user().await;
            selected = Some(refreshed);
            reviewer_client = Some(client);
        }
        let user = user.map_err(reviewer_identity_error)?;
        if selected
            .as_ref()
            .is_some_and(|credential| credential.user_id() != user.id.get())
        {
            return Err(PublicationError::AccountUnavailable.into());
        }
        Ok((user.id, selected, reviewer_client))
    }

    // The prior 401 definitively refused the write. Unknown delivery never enters here.
    async fn retry_unauthenticated_review(
        &self,
        gate: &ReviewGate<'_>,
        target: &PullTarget,
        intent: &ReviewIntent,
        credential: &ReviewerCredential,
        body: &str,
    ) -> Result<Option<ReviewWrite>, ServiceError> {
        if self.dispatch_mode().await == DispatchMode::Stopped {
            return Ok(None);
        }
        let refreshed = self.refresh_reviewer(credential).await?;
        let client = self.reviewer_client(&refreshed).await?;
        let user = client
            .authenticated_user()
            .await
            .map_err(reviewer_identity_error)?;
        if user.id != intent.author {
            return Err(PublicationError::AccountUnavailable.into());
        }
        let binding = binding(intent);
        if self
            .forge
            .review_preflight(target, &intent.head, intent.author, intent.decision)
            .await?
            != intent.pull_author
        {
            return Err(PublicationError::Unverified.into());
        }
        let mut admitted = Ok(None);
        let write = client
            .submit_review(target, &binding, body, async {
                admitted = self.admit_review_write(gate, |_| Ok(())).await;
                matches!(&admitted, Ok(Some(())))
            })
            .await;
        admitted?;
        Ok((!matches!(write, ReviewWrite::Withheld)).then_some(write))
    }

    async fn reviewer_client(
        &self,
        credential: &ReviewerCredential,
    ) -> Result<GitHub, ServiceError> {
        if credential.host() != GITHUB_HOST {
            return Err(PublicationError::AccountUnavailable.into());
        }
        self.forge
            .with_review_bearer(
                credential.access_token(),
                NonZeroU64::new(credential.user_id())
                    .ok_or(PublicationError::AccountUnavailable)?,
            )
            .await
            .map_err(reviewer_identity_error)
    }

    async fn refresh_reviewer(
        &self,
        credential: &ReviewerCredential,
    ) -> Result<ReviewerCredential, PublicationError> {
        self.github_accounts
            .refresh_rejected(credential)
            .await
            .map_err(|_| PublicationError::AccountUnavailable)
    }

    async fn reconcile_review(
        &self,
        task: &str,
        target: &PullTarget,
        publication: &ReviewPublication,
        body: &ReviewBody,
    ) -> Result<bool, ServiceError> {
        use ReviewPublicationOutcome::{
            AccessRefused, Deferred, FinalAttempt, FinalAttemptDeferred, Pending, Refused,
            ResubmissionDeferred, Resubmitted, Submitted, Verified,
        };

        let intent = &publication.intent;
        let binding = binding(intent);
        let review = match publication.outcome {
            Pending
            | Resubmitted
            | FinalAttempt
            | Deferred(_)
            | ResubmissionDeferred(_)
            | FinalAttemptDeferred(_) => {
                self.forge
                    .find_review(target, &binding, &body.marker, &body.text)
                    .await?
            }
            Submitted(id) | Verified(id) => Some(
                self.forge
                    .read_review(target, &binding, id)
                    .await
                    .map_err(verified_review_error)?,
            ),
            Refused => return Err(blocked_response(publication, PublicationBlock::Refused).into()),
            AccessRefused => {
                return Err(blocked_response(publication, PublicationBlock::AccessRefused).into());
            }
        };
        let Some(review) = review else {
            if publication.outcome == FinalAttempt {
                return Err(
                    blocked_response(publication, PublicationBlock::AttemptsExhausted).into(),
                );
            }
            return Ok(false);
        };
        if review.body != body.text {
            return Err(PublicationError::Unverified.into());
        }
        if publication.outcome != Verified(review.id) {
            self.record_review(task, intent, Verified(review.id))
                .await?;
        }
        Ok(true)
    }

    pub(super) async fn require_published_approval(
        &self,
        row: &TaskRow,
        target: &PullTarget,
    ) -> Result<(), ServiceError> {
        let task = &row.task;
        let Some(Verdict::Reviewed {
            head,
            decision: Review::Approve,
            ..
        }) = task.verdict()
        else {
            return Ok(());
        };
        let Some(instance) = task.applied_review_instance() else {
            return Ok(());
        };
        let publication = self
            .state
            .lock()
            .await
            .store
            .review_publication(&task.identity().id, &instance)?;
        let Some(publication) = publication else {
            if task.has_batch_approval() {
                return Err(PublicationError::Unverified.into());
            }
            // Approvals applied before publication shipped keep their original authority.
            return Ok(());
        };
        let intent = &publication.intent;
        let ReviewPublicationOutcome::Verified(review_id) = publication.outcome else {
            return Err(PublicationError::Unverified.into());
        };
        let publication_head = task.approval_publication_head(head);
        if intent.head != *publication_head
            || intent.decision != Review::Approve
            || task
                .pull_request()
                .is_none_or(|pr| pr.url != intent.pull_url)
        {
            return Err(PublicationError::Unverified.into());
        }
        let review_binding = binding(intent);
        let review = if publication_head == head {
            self.forge
                .read_review(target, &review_binding, review_id)
                .await
        } else {
            self.forge
                .read_review_for_heads(target, &review_binding, review_id, &[&intent.head, head])
                .await
        }
        .map_err(verified_review_error)?;
        if digest(&review.body) != intent.body_digest {
            return Err(PublicationError::Unverified.into());
        }
        Ok(())
    }

    async fn record_review(
        &self,
        task: &str,
        intent: &ReviewIntent,
        outcome: ReviewPublicationOutcome,
    ) -> Result<(), ServiceError> {
        self.record_review_response(task, intent, outcome, None)
            .await
    }

    async fn record_review_response(
        &self,
        task: &str,
        intent: &ReviewIntent,
        outcome: ReviewPublicationOutcome,
        response: Option<&str>,
    ) -> Result<(), ServiceError> {
        // Receipts settle the durable intent even if the gate for applying the
        // verdict went stale while GitHub was responding.
        let _projects = self.project_writes.read().await;
        self.storage.database().verify()?;
        self.state.lock().await.store.record_review_publication(
            task,
            intent,
            outcome,
            response,
            event("review_publication").at,
        )?;
        Ok(())
    }
}

fn write_cause(write: &ReviewWrite) -> Option<String> {
    match write {
        ReviewWrite::Http { status, message } if message.is_empty() => {
            Some(format!("GitHub HTTP {status}"))
        }
        ReviewWrite::Http { status, message } => Some(format!("GitHub HTTP {status}: {message}")),
        ReviewWrite::Unknown(cause) => Some(cause.clone()),
        _ => None,
    }
}

fn blocked_response(record: &ReviewPublication, fallback: PublicationBlock) -> PublicationError {
    let Some(response) = &record.response else {
        return match fallback {
            PublicationBlock::Refused => PublicationError::Refused,
            PublicationBlock::AccessRefused => PublicationError::AccessRefused,
            PublicationBlock::AttemptsExhausted => PublicationError::AttemptsExhausted,
        };
    };
    PublicationError::Blocked {
        error: fallback,
        pull_url: record.intent.pull_url.clone(),
        response: response.clone(),
    }
}

/// The state of a claimed attempt which definitely wasn't delivered.
fn deferred(claim: ReviewPublicationOutcome, until: SystemTime) -> ReviewPublicationOutcome {
    match claim {
        ReviewPublicationOutcome::FinalAttempt => {
            ReviewPublicationOutcome::FinalAttemptDeferred(until)
        }
        ReviewPublicationOutcome::Resubmitted => {
            ReviewPublicationOutcome::ResubmissionDeferred(until)
        }
        _ => ReviewPublicationOutcome::Deferred(until),
    }
}

fn binding(intent: &ReviewIntent) -> ReviewBinding<'_> {
    ReviewBinding {
        author: intent.author,
        pull_author: intent.pull_author,
        head: &intent.head,
        decision: intent.decision,
    }
}

fn review_body(instance: &str, summary: &str, findings: &[String]) -> ReviewBody {
    let marker = format!("<!-- nucleus-review:{} -->", digest(instance));
    let mut body = summary.trim().replace("\r\n", "\n");
    if !findings.is_empty() {
        body.push_str("\n\nFindings\n");
        for title in findings {
            body.push_str("\n- ");
            body.push_str(title.trim());
        }
    }
    body.push_str("\n\n");
    body.push_str(&marker);
    ReviewBody {
        marker,
        digest: digest(&body),
        text: body,
    }
}

fn digest(body: &str) -> String {
    hex::encode(Sha256::digest(body.as_bytes()))
}

fn reviewer_identity_error(error: ForgeError) -> ServiceError {
    match error {
        ForgeError::Credential => PublicationError::AccountUnavailable.into(),
        ForgeError::Status(status) if matches!(status.as_u16(), 401 | 403 | 404) => {
            PublicationError::AccountUnavailable.into()
        }
        error => error.into(),
    }
}

fn verified_review_error(error: ReviewError) -> ServiceError {
    match error {
        ReviewError::Forge(ForgeError::Status(status)) if status.as_u16() == 404 => {
            PublicationError::Unverified.into()
        }
        error => error.into(),
    }
}

#[cfg(test)]
mod tests;
