//! The execution snapshot comes from admission, before claim. Compare the
//! signed answer to that snapshot and to the actual frozen provider inputs,
//! never to fields supplied only by the same HTTP reply.
use super::{ActivityError, Execution, ExecutorSpendClaimRequest, ProductionHubuActivities};
use crate::workflow::ProviderAccess;
use chrono::Utc;
use serde_json::json;
use stack_bootstrap::grant::{self, SignedGrant};

fn rejected(code: &str) -> ActivityError {
    ActivityError::Proven(code.into())
}

fn invalid() -> ActivityError {
    rejected("authorization_signature_invalid")
}

fn mismatch() -> ActivityError {
    rejected("authorization_mismatch")
}

fn replay() -> ActivityError {
    rejected("authorization_replayed")
}

pub(super) fn cost_hash(e: &Execution) -> String {
    grant::digest(json!({
        "execution_id": e.execution_id,
        "workload_type":e.workload_type,
        "provider":e.provider,
        "adapter":e.adapter,
        "model":e.model,
        "provider_config_version":e.provider_config_version,
        "provider_config_digest":e.provider_config_digest,
        "input_schema_version":e.input_schema_version,
        "normalized_input":e.normalized_input,
        "pricing_schema_version":e.pricing_schema_version,
        "pricing_snapshot":e.pricing_snapshot,
    }))
}

impl ProductionHubuActivities {
    fn verify_grant(
        &self,
        e: &Execution,
        claim_id: &str,
        signed: &SignedGrant,
    ) -> Result<(), ActivityError> {
        let (run_id, key) = self.client.grant_verifier.as_ref().ok_or_else(invalid)?;
        signed.verify(run_id, key, Utc::now()).map_err(rejected)?;
        self.match_execution(e, claim_id, signed)
    }

    fn match_execution(
        &self,
        e: &Execution,
        claim_id: &str,
        signed: &SignedGrant,
    ) -> Result<(), ActivityError> {
        let a = self
            .repository
            .get_hubu_authorization_snapshot(&e.execution_id)
            .map_err(|_| mismatch())?;
        let g = &signed.grant;
        if claim_id.is_empty()
            || g.claim_id != claim_id
            || g.spend_auth_token_id != e.hubu_token_reference.as_str()
            || g.spend_auth_token_id != e.hubu_authorization_id
            || g.spend_auth_token_id != a.spend_auth_token_id
            || g.account_id != e.account_id
            || g.account_id != a.account_id
            || g.agent_id != a.agent_id
            || g.operation_key != e.operation_key
            || g.operation_key != a.operation_key
            || g.operation_key != format!("hubu-decision:{}", a.decision_id)
            || g.target != e.target
            || g.max_amount.scale != crate::provider_contract::UNITS_SCALE
            || g.max_amount.units != e.authorized_units.to_string()
            || e.authorized_units != a.amount_units
            || g.max_amount.currency != e.authorization_currency.to_ascii_lowercase()
            || !a.currency.eq_ignore_ascii_case(&g.max_amount.currency)
            || e.execution_scope.as_ref() != Some(&a.execution_scope)
            || g.scope_hash != grant::scope_hash(&e.execution_scope, &cost_hash(e))
        {
            return Err(mismatch());
        }
        Ok(())
    }

    /// This check cannot authorize submit. The signature authenticates a
    /// fresh inspection of the original signed grant's durable digest, even
    /// when its per-run verification key is no longer available.
    pub(super) fn verified_poll(&self, e: &Execution) -> Result<(), ActivityError> {
        let (run_id, key) = self.client.grant_verifier.as_ref().ok_or_else(invalid)?;
        let claim_id = e.hubu_claim_id.as_deref().ok_or_else(mismatch)?;
        let signed = self.repository.read_grant(e).map_err(|_| invalid())?;
        self.match_execution(e, claim_id, &signed)?;
        let hash = self.repository.poll_checkpoint(e).map_err(|_| mismatch())?;
        let nonce = grant::poll_nonce().map_err(|_| invalid())?;
        let path = format!(
            "/spend/executor/claim?claim_id={}&poll_nonce={nonce}&operation_hash={hash}",
            super::percent_encode_query(claim_id)
        );
        let response: super::OwnerClaimResponse =
            super::retry_transport(|| self.client.get_json(&path)).map_err(|err| match err {
                super::HttpClientError::Json(_) => invalid(),
                _ => super::map_activity_error(err),
            })?;
        let claim = response.claim;
        if claim.status != "claimed"
            || claim.spend.status != "claimed"
            || claim.reconciliation_required
            || response.reconciled_at.is_some()
            || response.reconciliation_outcome.is_some()
            || response.reconciled_by_user_id.is_some()
            || claim.finalized_at.is_some()
            || claim.settlement_id.is_some()
            || claim.spend.budget_hold.status != "claimed"
        {
            return Err(rejected("hubu_claim_not_active"));
        }
        let proof = claim.poll_inspection.ok_or_else(invalid)?;
        proof
            .verify(run_id, key, &nonce, &signed, &hash, Utc::now())
            .map_err(rejected)?;
        if claim.claim_id != claim_id
            || claim.claim_expires_at != proof.inspection.claim_expires_at
            || claim.spend.spend_auth_token_id != e.hubu_token_reference.as_str()
            || claim.spend.account_id != e.account_id
            || claim.spend.agent_id != signed.grant.agent_id
            || format!("hubu-decision:{}", claim.spend.decision_id) != e.operation_key
            || claim.spend.execution_scope != e.execution_scope
            || claim.spend.authorized_units() != Some(e.authorized_units)
            || !claim
                .spend
                .currency
                .eq_ignore_ascii_case(&e.authorization_currency)
            || self.repository.poll_checkpoint(e).map_err(|_| mismatch())? != hash
        {
            return Err(mismatch());
        }
        Ok(())
    }

    pub(super) fn signed_claim(&self, e: &Execution) -> Result<String, ActivityError> {
        let claim = self
            .client
            .claim(&ExecutorSpendClaimRequest {
                spend: self.spend(e),
                target: e.target.clone(),
                cost_hash: cost_hash(e),
            })
            .map_err(|err| match err {
                super::HttpClientError::Json(_) => invalid(),
                _ => super::map_activity_error(err),
            })?;
        let signed = claim.signed.ok_or_else(invalid)?;
        self.verify_grant(e, &claim.claim_id, &signed)?;
        if claim.status != "claimed"
            || claim.reconciliation_required
            || claim.finalized_at.is_some()
        {
            return Err(mismatch());
        }
        // Reconciliation can recover a lost claim id for release. It can
        // never schedule a fresh submission, or reset the single-use marker.
        if e.status != "reconciliation_required"
            && !self
                .repository
                .accept_grant(e, &signed)
                .map_err(|_| invalid())?
        {
            return Err(replay());
        }
        Ok(claim.claim_id)
    }

    pub(super) fn verified_claim(&self, e: &Execution) -> Result<(), ActivityError> {
        let claim_id = e.hubu_claim_id.as_deref().ok_or_else(mismatch)?;
        let signed = self.repository.read_grant(e).map_err(|_| invalid())?;
        self.verify_grant(e, claim_id, &signed)
    }

    pub(super) fn require_single_use(
        &self,
        e: &Execution,
        access: ProviderAccess,
    ) -> Result<(), ActivityError> {
        if !self
            .repository
            .check_single_use(e, access)
            .map_err(|_| invalid())?
        {
            return Err(replay());
        }
        Ok(())
    }
}
