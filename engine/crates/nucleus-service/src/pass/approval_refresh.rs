use nucleus_core::{Action, Head, Observation, Phase};
use sha2::{Digest, Sha256};

use crate::{Service, ServiceError, event, review_publication::ReviewGate, volume::Limit};
use nucleus_work::Checkout;

impl Service {
    pub(super) async fn try_carry_approval(
        &self,
        gate: &ReviewGate<'_>,
        checkout: &Checkout<'_>,
        observation: &Observation,
        base: &Head,
    ) -> Result<Option<Action>, ServiceError> {
        let row = gate.row;
        let plan = row.task.plan_reconciliation(observation);
        let Some((approved, approved_base, head)) = plan.approval_refresh() else {
            return Ok(None);
        };
        let (old, old_base, new, new_base) = (
            approved.clone(),
            approved_base.clone(),
            head.clone(),
            base.clone(),
        );
        let comparison = self
            .checkout_job(
                checkout,
                "comparing the approved patch",
                Limit::Check,
                move |checkout| {
                    let approved_patch = checkout.review_patch(&old, &old_base)?;
                    let refreshed_patch = checkout.review_patch(&new, &new_base)?;
                    Ok((approved_patch == refreshed_patch).then(|| {
                        (
                            hex::encode(Sha256::digest(&approved_patch)),
                            hex::encode(Sha256::digest(&refreshed_patch)),
                        )
                    }))
                },
            )
            .await;
        let (approved_digest, new_digest) = match comparison {
            Ok(Some(digests)) => digests,
            Err(error) if crate::volume::busy(&error) => return Err(error.into()),
            _ => return Ok(None),
        };
        let mut audit = event("approval_carried_over");
        audit.detail = serde_json::json!({
            "summary": format!("Approval kept: rebase left the diff unchanged\nApproved head {approved}\nNew head {head}"),
            "approvedHead": approved,
            "approvedBase": approved_base,
            "newHead": head,
            "baseTip": base,
            "approvedPatchDigest": approved_digest,
            "newPatchDigest": new_digest,
        }).to_string();
        let Some(updated) = plan.carry_approval(base.clone()) else {
            return Ok(None);
        };
        let _projects = self.project_writes.read().await;
        self.save_with(row, updated, &audit, |state| {
            gate.check(self, state).map(|()| None)
        })
        .await?;
        Ok(Some(Action::Advance(Phase::Merging)))
    }
}
