use crate::{
    execution::Execution,
    execution_scope::ExecutionScope,
    workflow::{ActivityError, HubuActivities},
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

mod grants;
mod transport;

use self::transport as simple_http;
pub use self::transport::HttpClientError;

const CREDENTIAL_CHECK_PATH: &str =
    "/spend/executor/reconciliation?operational_probe=gongbu_credential_check";

#[derive(Clone)]
pub struct HubuClient {
    base_url: String,
    executor_token: Option<ExecutorToken>,
    grant_verifier: Option<([u8; 16], [u8; 32])>,
}

#[derive(Clone)]
struct ExecutorToken(Vec<u8>);

impl Drop for ExecutorToken {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

impl std::fmt::Debug for HubuClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HubuClient")
            .field("base_url", &self.base_url)
            .field(
                "executor_token",
                &self.executor_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Only idempotent executor operations opt in. No HTTP rejection, malformed
/// response, signature failure or provider operation enters this retry path.
fn retry_transport<T>(
    request: impl Fn() -> Result<T, HttpClientError>,
) -> Result<T, HttpClientError> {
    match request() {
        Err(HttpClientError::Io(_)) => {
            std::thread::sleep(std::time::Duration::from_millis(50));
            request()
        }
        result => result,
    }
}

impl HubuClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: trim_trailing_slash(base_url.into()),
            executor_token: None,
            grant_verifier: None,
        }
    }

    pub fn with_bootstrap(mut self, bootstrap: stack_bootstrap::Gongbu) -> Self {
        self.grant_verifier = Some((bootstrap.run_id, bootstrap.verify_key));
        self.with_executor_token(bootstrap.executor_token().as_bytes().to_vec())
    }

    pub(crate) fn with_executor_token(mut self, token: impl Into<Vec<u8>>) -> Self {
        self.executor_token = Some(ExecutorToken(token.into()));
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn health(&self) -> Result<serde_json::Value, HttpClientError> {
        simple_http::get_json(&format!("{}/health", self.base_url))
    }

    pub fn version(&self) -> Result<HubuVersion, HttpClientError> {
        simple_http::get_json(&format!("{}/version", self.base_url))
    }

    /// Verify that the per-start credential reaches a protected Hubu route
    /// without performing an execution or mutating Hubu state.
    pub fn check_credential(&self) -> Result<serde_json::Value, HttpClientError> {
        self.get_json(CREDENTIAL_CHECK_PATH)
    }

    pub fn validate(
        &self,
        request: &ExecutorSpendRequest,
    ) -> Result<ExecutorSpendResponse, HttpClientError> {
        retry_transport(|| self.post_json("/spend/executor/validate", request))
    }

    pub fn resolve(
        &self,
        request: &ExecutorSpendResolveRequest,
    ) -> Result<ExecutorSpendResponse, HttpClientError> {
        retry_transport(|| self.post_json("/spend/executor/resolve", request))
    }

    pub fn claim(
        &self,
        request: &ExecutorSpendClaimRequest,
    ) -> Result<ExecutorSpendClaimResponse, HttpClientError> {
        retry_transport(|| self.post_json("/spend/executor/claim", request))
    }

    pub fn inspect_claim(
        &self,
        claim_id: &str,
    ) -> Result<ExecutorSpendClaimResponse, HttpClientError> {
        retry_transport(|| self.get_claim(claim_id))
    }

    fn get_claim<T: DeserializeOwned>(&self, claim_id: &str) -> Result<T, HttpClientError> {
        let url = format!(
            "{}/spend/executor/claim?claim_id={}",
            self.base_url,
            percent_encode_query(claim_id)
        );
        match self.executor_token.as_ref().map(|token| token.0.as_slice()) {
            Some(token) => simple_http::get_json_authenticated(&url, Some(token)),
            None => simple_http::get_json(&url),
        }
    }

    pub fn settle(
        &self,
        request: &ExecutorSpendFinalizationRequest,
    ) -> Result<ExecutorSpendSettlementResponse, HttpClientError> {
        retry_transport(|| self.post_json("/spend/executor/settle", request))
    }

    pub fn release(
        &self,
        request: &ExecutorSpendFinalizationRequest,
    ) -> Result<ExecutorSpendClaimResponse, HttpClientError> {
        self.post_json("/spend/executor/release", request)
    }

    fn post_json<T, R>(&self, path: &str, body: &T) -> Result<R, HttpClientError>
    where
        T: Serialize,
        R: for<'de> Deserialize<'de>,
    {
        let url = format!("{}{}", self.base_url, path);
        match self.executor_token.as_ref().map(|token| token.0.as_slice()) {
            Some(token) => simple_http::post_json_authenticated(&url, body, Some(token)),
            None => simple_http::post_json(&url, body),
        }
    }

    fn get_json<R>(&self, path: &str) -> Result<R, HttpClientError>
    where
        R: for<'de> Deserialize<'de>,
    {
        let url = format!("{}{}", self.base_url, path);
        match self.executor_token.as_ref().map(|token| token.0.as_slice()) {
            Some(token) => simple_http::get_json_authenticated(&url, Some(token)),
            None => simple_http::get_json(&url),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HubuVersion {
    #[serde(default)]
    pub executor_receipt_cost_basis_v1: bool,
    pub product_version: String,
    pub executor_contract: String,
    #[serde(default)]
    pub source_commit: Option<String>,
}

/// Production Hubu activity bridge. It only connects to the operator-provided
/// Hubu endpoint; it contains no installation, provisioning, or lifecycle code.
pub struct ProductionHubuActivities {
    client: HubuClient,
    repository: crate::execution::Repository,
}

pub trait SpendAuthorizationResolver {
    fn resolve_authorization(
        &self,
        spend_auth_token_id: &str,
    ) -> Result<ExecutorSpendResponse, HttpClientError>;
}

impl SpendAuthorizationResolver for HubuClient {
    fn resolve_authorization(
        &self,
        spend_auth_token_id: &str,
    ) -> Result<ExecutorSpendResponse, HttpClientError> {
        self.resolve(&ExecutorSpendResolveRequest {
            spend_auth_token_id: spend_auth_token_id.into(),
        })
    }
}

impl SpendAuthorizationResolver for ProductionHubuActivities {
    fn resolve_authorization(
        &self,
        spend_auth_token_id: &str,
    ) -> Result<ExecutorSpendResponse, HttpClientError> {
        self.client.resolve_authorization(spend_auth_token_id)
    }
}

impl ProductionHubuActivities {
    pub fn new(client: HubuClient, repository: crate::execution::Repository) -> Self {
        Self { client, repository }
    }

    pub(crate) fn spend(&self, execution: &Execution) -> ExecutorSpendRequest {
        let (merchant, execution_scope) = match &execution.execution_scope {
            Some(scope) => (None, Some(scope.clone())),
            None => (Some("gongbu.execution".into()), None),
        };
        ExecutorSpendRequest {
            contract_version: gongbu_build_info::HUBU_EXECUTOR_CONTRACT.into(),
            spend_auth_token_id: execution.hubu_token_reference.as_str().into(),
            agent_id: None,
            account_id: Some(execution.account_id.clone()),
            amount: ExactAmount::from_units(
                execution.authorized_units,
                &execution.authorization_currency,
            ),
            merchant,
            execution_scope,
            // Hubu owns task correlation in the authorization snapshot. Gongbu
            // omits the untrusted duplicate and lets Hubu return the stored value.
            task_id: None,
        }
    }
}

impl ProductionHubuActivities {
    /// The Hubu claim to finalize. An execution that never recorded its
    /// claim, such as after a lost claim response, recovers it by replaying
    /// the identical claim: Hubu returns the existing claim, including its
    /// terminal state, without claiming twice.
    fn finalization_claim_id(&self, execution: &Execution) -> Result<String, ActivityError> {
        match execution.hubu_claim_id.as_deref() {
            Some(claim_id) => Ok(claim_id.to_owned()),
            None => self.claim(execution),
        }
    }
}

impl HubuActivities for ProductionHubuActivities {
    fn preflight(&self, execution: &Execution) -> Result<(), ActivityError> {
        self.client
            .validate(&self.spend(execution))
            .map(|_| ())
            .map_err(map_activity_error)
    }

    fn claim(&self, execution: &Execution) -> Result<String, ActivityError> {
        self.signed_claim(execution)
    }

    fn verify_provider_access(
        &self,
        execution: &Execution,
        access: crate::workflow::ProviderAccess,
    ) -> Result<(), ActivityError> {
        // A fresh inspection can only authorize reading the checkpointed
        // operation. Only the original grant can authorize submission.
        match access {
            crate::workflow::ProviderAccess::Poll => self.verified_poll(execution),
            crate::workflow::ProviderAccess::Submit => {
                self.validate_claim(execution)?;
                self.require_single_use(execution, access)
            }
        }
    }

    fn validate_claim(&self, execution: &Execution) -> Result<(), ActivityError> {
        self.verified_claim(execution)?;
        let claim_id = execution
            .hubu_claim_id
            .as_deref()
            .ok_or_else(|| ActivityError::Proven("hubu_claim_missing".into()))?;
        let claim = self
            .client
            .inspect_claim(claim_id)
            .map_err(map_activity_error)?;
        if claim.claim_id == claim_id
            && !claim.reconciliation_required
            && claim.finalized_at.is_none()
            && matches!(claim.status.as_str(), "claimed" | "active")
            && claim.spend.spend_auth_token_id == execution.hubu_token_reference.as_str()
            && claim.spend.account_id == execution.account_id
        {
            // A slow response must not carry a valid grant past its deadline.
            self.verified_claim(execution)
        } else {
            Err(ActivityError::Proven("hubu_claim_not_active".into()))
        }
    }

    fn settle(
        &self,
        execution: &Execution,
        receipt_id: &str,
        amount_units: i64,
    ) -> Result<String, ActivityError> {
        let receipt = self
            .repository
            .get_receipt_for_execution(&execution.execution_id)
            .map_err(|_| ActivityError::Proven("gongbu_receipt_missing".into()))?;
        if receipt.receipt_id != receipt_id || receipt.settlement_units != amount_units {
            return Err(ActivityError::Proven("gongbu_receipt_mismatch".into()));
        }
        self.client
            .settle(&ExecutorSpendFinalizationRequest {
                claim_id: self.finalization_claim_id(execution)?,
                receipt: Some(ProviderReceipt {
                    cost_basis: receipt.cost_basis,
                    actual_vendor_cost: receipt.actual_vendor_cost,
                    provider_request_id: receipt.provider_request_id,
                    price_model_snapshot: receipt.price_model_snapshot,
                    artifact_reference: format!("gongbu://execution/{}", execution.execution_id),
                }),
            })
            .map(|settlement| settlement.settlement_id)
            .map_err(map_activity_error)
    }

    fn release(&self, execution: &Execution) -> Result<(), ActivityError> {
        self.client
            .release(&ExecutorSpendFinalizationRequest {
                claim_id: self.finalization_claim_id(execution)?,
                receipt: None,
            })
            .map(|_| ())
            .map_err(map_activity_error)
    }

    fn sync_owner_resolution(
        &self,
        execution: &Execution,
        now: &str,
    ) -> crate::execution::Result<bool> {
        if execution.status != "reconciliation_required" {
            return Ok(false);
        }
        let Some(claim_id) = execution.hubu_claim_id.as_deref() else {
            return Ok(false);
        };
        // A transport failure or an older Hubu response leaves the local
        // reconciliation obligation intact.
        let Ok(response) = self.client.get_claim::<OwnerClaimResponse>(claim_id) else {
            return Ok(false);
        };
        let Some((finalized_at, outcome)) = response.verified_outcome(
            claim_id,
            execution.hubu_token_reference.as_str(),
            &execution.account_id,
        ) else {
            return Ok(false);
        };
        self.repository.record_hubu_owner_resolution(
            execution,
            finalized_at,
            outcome,
            response.claim.settlement_id.as_deref(),
            now,
        )?;
        Ok(true)
    }
}

#[derive(Deserialize)]
struct OwnerClaimResponse {
    #[serde(flatten)]
    claim: ExecutorSpendClaimResponse,
    reconciliation_outcome: Option<String>,
    reconciled_at: Option<String>,
    reconciled_by_user_id: Option<String>,
}

impl OwnerClaimResponse {
    fn verified_outcome(&self, claim_id: &str, token: &str, account: &str) -> Option<(&str, &str)> {
        let claim = &self.claim;
        if claim.claim_id != claim_id
            || claim.spend.spend_auth_token_id != token
            || claim.spend.account_id != account
            || claim.reconciliation_required
            || self.reconciled_by_user_id.as_deref()?.trim().is_empty()
        {
            return None;
        }
        let finalized_at = claim.finalized_at.as_deref()?;
        chrono::DateTime::parse_from_rfc3339(finalized_at).ok()?;
        chrono::DateTime::parse_from_rfc3339(self.reconciled_at.as_deref()?).ok()?;
        let outcome = self.reconciliation_outcome.as_deref()?;
        match (
            claim.status.as_str(),
            outcome,
            claim.settlement_id.as_deref(),
        ) {
            ("settled", "vendor_billed", Some(id)) if !id.trim().is_empty() => {
                Some((finalized_at, outcome))
            }
            ("released", "vendor_did_not_bill", None) => Some((finalized_at, outcome)),
            _ => None,
        }
    }
}

fn map_activity_error(error: HttpClientError) -> ActivityError {
    if error.executor_credential_invalid() {
        return ActivityError::Proven("executor_credential_invalid".into());
    }
    match error {
        HttpClientError::Io(_)
        | HttpClientError::Status {
            status: 408 | 500..=599,
            ..
        } => ActivityError::Ambiguous("hubu_unavailable".into()),
        HttpClientError::Status { status, .. } if (400..500).contains(&status) => {
            ActivityError::Proven("hubu_request_rejected".into())
        }
        _ => ActivityError::Ambiguous("hubu_transport_ambiguous".into()),
    }
}

#[cfg(test)]
mod rejection_tests {
    use super::*;

    #[test]
    fn request_level_hubu_rejections_are_proven_and_redacted() {
        for (status, body) in [
            (401, "token=secret-value"),
            (403, "authorization scope account-private"),
            (410, "expired bearer credential"),
            (422, "provider rejected private prompt"),
            (429, "rate-limit account-private"),
        ] {
            assert_eq!(
                map_activity_error(HttpClientError::Status {
                    status,
                    body: body.into(),
                }),
                ActivityError::Proven("hubu_request_rejected".into())
            );
        }
    }

    /// Gongbu consumes the executor-neutral Hubu conformance corpus: every
    /// retry decision Hubu can return must map to the activity class the
    /// corpus assigns, so Gongbu never retries a rejected request as if it
    /// were ambiguous, or abandons an ambiguous one as if it were rejected.
    #[test]
    fn hubu_conformance_retry_decisions_map_to_gongbu_activity_classes() {
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../fixtures/hubu-executor-conformance-v5.json"
        ))
        .expect("parse Hubu executor conformance corpus");
        assert_eq!(corpus["protocol_version"], "hubu-spend-executor-v5");
        let decisions = corpus["retry_decisions"]
            .as_object()
            .expect("retry decision table");
        let mut checked = 0;
        for (name, decision) in decisions {
            let class = decision["gongbu_activity_class"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: missing gongbu_activity_class"));
            let error = match (&decision["observed"], class) {
                (_, "not_applicable") => continue,
                (serde_json::Value::Null, _) => HttpClientError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "response lost",
                )),
                (observed, _) => HttpClientError::Status {
                    status: observed["status"].as_u64().unwrap() as u16,
                    body: observed["error_contains"].as_str().unwrap_or("").into(),
                },
            };
            let expected = match class {
                "proven" => ActivityError::Proven("hubu_request_rejected".into()),
                "ambiguous" => ActivityError::Ambiguous("hubu_unavailable".into()),
                other => panic!("{name}: unknown Gongbu activity class {other}"),
            };
            assert_eq!(map_activity_error(error), expected, "retry decision {name}");
            checked += 1;
        }
        assert!(checked >= 10, "corpus retry decisions were not exercised");
    }

    #[test]
    fn dependency_transport_loss_remains_ambiguous() {
        let error = HttpClientError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "endpoint unavailable",
        ));
        assert_eq!(
            map_activity_error(error),
            ActivityError::Ambiguous("hubu_unavailable".into())
        );
    }
}

fn percent_encode_query(value: &str) -> String {
    value
        .bytes()
        .flat_map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                vec![byte as char]
            }
            _ => format!("%{byte:02X}").chars().collect(),
        })
        .collect()
}

fn trim_trailing_slash(mut value: String) -> String {
    while value.ends_with('/') {
        value.pop();
    }
    value
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutorSpendRequest {
    /// Always `hubu-spend-executor-v5`: the request carries the exact
    /// authorization in micro-units.
    pub contract_version: String,
    pub spend_auth_token_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    pub amount: ExactAmount,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merchant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_scope: Option<ExecutionScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExecutorSpendResolveRequest {
    pub spend_auth_token_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
/// v5 claim: the authorization token plus Gongbu's account, amount and
/// scope assertions. Hubu derives the operation key from the stored decision.
pub struct ExecutorSpendClaimRequest {
    pub target: String,
    pub cost_hash: String,
    #[serde(flatten)]
    pub spend: ExecutorSpendRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutorSpendResponse {
    pub reason: String,
    pub spend_auth_token_id: String,
    pub decision_id: String,
    pub account_id: String,
    pub agent_id: String,
    /// The exact authorization from a `hubu-spend-executor-v5` Hubu; older
    /// Hubu releases send only `amount_cents`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<ExactAmount>,
    #[serde(default)]
    pub amount_cents: i64,
    pub currency: String,
    pub merchant: Option<String>,
    pub execution_scope: Option<ExecutionScope>,
    pub task_id: Option<String>,
    pub lease_profile: String,
    pub status: String,
    pub expires_at: String,
    pub budget_hold: BudgetHold,
}

/// A Hubu money object: `units` of 10^-`scale` of `currency`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExactAmount {
    pub units: String,
    pub scale: u32,
    pub currency: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

impl ExactAmount {
    pub fn from_units(units: i64, currency: &str) -> Self {
        Self {
            units: units.to_string(),
            scale: crate::provider_contract::UNITS_SCALE,
            currency: currency.to_ascii_lowercase(),
            display: None,
        }
    }
}

impl ExecutorSpendResponse {
    /// The exact authorization in micro-units. Gongbu requires a v5 Hubu,
    /// which always reports it; an authorization without one, at another
    /// scale, in another currency, or inconsistent with its own cent
    /// projection is refused.
    pub fn authorized_units(&self) -> Option<i64> {
        let amount = self.amount.as_ref()?;
        if amount.scale != crate::provider_contract::UNITS_SCALE
            || !amount.currency.eq_ignore_ascii_case(&self.currency)
        {
            return None;
        }
        let units = amount
            .units
            .parse::<i64>()
            .ok()
            .filter(|units| *units >= 0)?;
        (crate::provider_contract::units_to_minor_ceil(units) == self.amount_cents).then_some(units)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutorSpendClaimResponse {
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub signed: Option<stack_bootstrap::grant::SignedGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_inspection: Option<stack_bootstrap::grant::SignedPollInspection>,
    pub claim_id: String,
    pub lease_profile: String,
    pub status: String,
    pub claimed_at: String,
    pub claim_expires_at: String,
    pub finalized_at: Option<String>,
    pub settlement_id: Option<String>,
    pub reconciliation_required: bool,
    pub spend: ExecutorSpendResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
/// v4.4 settle/release, identified by the Hubu claim.
pub struct ExecutorSpendFinalizationRequest {
    pub claim_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ProviderReceipt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderReceipt {
    #[serde(
        default,
        skip_serializing_if = "crate::provider_contract::SettlementCostBasis::is_legacy"
    )]
    pub cost_basis: crate::provider_contract::SettlementCostBasis,
    pub actual_vendor_cost: crate::provider_contract::ActualVendorCost,
    pub provider_request_id: String,
    pub price_model_snapshot: serde_json::Value,
    pub artifact_reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutorSpendSettlementResponse {
    pub settlement_id: String,
    pub claim_id: String,
    pub status: String,
    pub receipt: serde_json::Value,
    pub spend: ExecutorSpendResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BudgetHold {
    pub hold_id: String,
    pub budget_id: String,
    pub status: String,
    pub amount: ExactAmount,
    pub consumed_amount: ExactAmount,
    pub frozen_amount: ExactAmount,
    pub remaining_amount: ExactAmount,
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
    };

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn owner_claim_resolution_requires_matching_finalized_authoritative_evidence() {
        let at = "2026-11-24T00:00:00Z";
        let amount = json!(ExactAmount::from_units(5_000_000, "USD"));
        let mut payload = json!({
            "claim_id": "claim-1", "lease_profile": "default", "status": "settled",
            "claimed_at": at, "claim_expires_at": at, "finalized_at": at,
            "settlement_id": "settlement-1", "reconciliation_required": false,
            "reconciliation_outcome": "vendor_billed", "reconciled_at": at,
            "reconciled_by_user_id": "owner-1",
            "spend": {
                "reason": "fixture", "spend_auth_token_id": "token-1", "decision_id": "decision-1",
                "account_id": "account-1", "agent_id": "agent-1", "amount": amount,
                "amount_cents": 500, "currency": "USD", "lease_profile": "default", "status": "settled",
                "expires_at": at, "budget_hold": {
                    "hold_id": "hold-1", "budget_id": "budget-1", "status": "settled", "amount": amount,
                    "consumed_amount": amount, "frozen_amount": amount, "remaining_amount": amount
                }
            }
        });
        let resolution = |payload| {
            let parsed: OwnerClaimResponse = serde_json::from_value(payload).unwrap();
            parsed
                .verified_outcome("claim-1", "token-1", "account-1")
                .map(|(when, outcome)| (when.to_owned(), outcome.to_owned()))
        };
        assert_eq!(
            resolution(payload.clone()),
            Some((at.into(), "vendor_billed".into()))
        );
        for (field, bad_value) in [
            ("claim_id", json!("claim-2")),
            ("status", json!("claimed")),
            ("reconciled_by_user_id", json!(null)),
            ("reconciled_at", json!("invalid timestamp")),
            ("reconciliation_required", json!(true)),
            ("reconciliation_outcome", json!(null)),
            ("settlement_id", json!(null)),
        ] {
            let mut mismatched = payload.clone();
            mismatched[field] = bad_value;
            assert_eq!(resolution(mismatched), None, "accepted invalid {field}");
        }
        for field in ["account_id", "spend_auth_token_id"] {
            let mut mismatched = payload.clone();
            mismatched["spend"][field] = json!("mismatched");
            assert_eq!(resolution(mismatched), None);
        }
        payload["status"] = json!("released");
        payload["reconciliation_outcome"] = json!("vendor_did_not_bill");
        payload["settlement_id"] = json!(null);
        assert_eq!(
            resolution(payload),
            Some((at.into(), "vendor_did_not_bill".into()))
        );
    }

    fn execution_params() -> crate::execution::CreateExecutionParams {
        let scope = crate::execution_scope::for_target("google", "gemini_developer_image").unwrap();
        crate::execution::CreateExecutionParams {
            account_id: "account-1".into(),
            operation_key: "operation-1".into(),
            hubu_authorization_id: "token-1".into(),
            hubu_claim_id: None,
            hubu_token_reference: crate::execution::HubuTokenReference::new("token-1").unwrap(),
            authorized_units: 100_0000,
            authorization_currency: "USD".into(),
            normalized_input: json!({"prompt":"cat","image_count":1}),
            input_hash: "sha256:input".into(),
            input_schema_version: 1,
            target: "image_generation/google/gemini_developer_image/gemini-image-v1".into(),
            config_version: "provider-v1".into(),
            workload_type: "image_generation".into(),
            provider: "google".into(),
            adapter: "gemini_developer_image".into(),
            model: "gemini-image-v1".into(),
            provider_config_version: "provider-v1".into(),
            provider_config_digest: format!("sha256:{}", "a".repeat(64)),
            pricing_snapshot: json!({
                "schema_version":2,"provider":"google","model":"gemini-image-v1",
                "catalog_version":"prices-v2","catalog_digest":format!("sha256:{}", "b".repeat(64)),
                "pricing_rule_id":"image","components":[{"unit":"image","rate_numerator_minor":100,"rate_denominator":1,"quantity":1}],
                "exact_estimate_numerator":"100","exact_estimate_denominator":"1",
                "estimated_amount_minor":100,"currency":"USD"
            }),
            pricing_schema_version: 2,
            execution_scope: Some(scope.clone()),
            created_at: "2026-08-25T00:00:00Z".into(),
        }
    }

    #[test]
    fn retry_is_limited_to_transport_and_never_retries_a_response() {
        use std::cell::Cell;
        let tries = Cell::new(0);
        for status in [408, 429, 500, 503] {
            let rejected = retry_transport::<()>(|| {
                tries.set(tries.get() + 1);
                Err(HttpClientError::Status {
                    status,
                    body: "rejected".into(),
                })
            });
            assert!(rejected.is_err());
            assert_eq!(tries.replace(0), 1);
        }
        let rejected = retry_transport::<()>(|| {
            tries.set(tries.get() + 1);
            Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
        });
        assert_eq!(
            map_activity_error(rejected.unwrap_err()),
            ActivityError::Ambiguous("hubu_unavailable".into())
        );
        assert_eq!(tries.get(), 2);
    }

    #[test]
    fn lost_claim_response_retries_once_then_returns_ambiguity() {
        let (client, paths) = fake_hubu(vec![None, None]);
        client
            .claim(&claim_request())
            .expect_err("ambiguous claim must reach the durable workflow");
        assert_eq!(
            paths.lock().expect("paths").clone(),
            vec!["/spend/executor/claim"; 2]
        );
    }

    #[test]
    fn claim_request_is_token_identified_and_omits_hubu_derived_identity() {
        let value = serde_json::to_value(claim_request()).unwrap();
        assert_eq!(value["spend_auth_token_id"], "token-1");
        assert!(value.get("task_id").is_none());
        assert!(value.get("operation_key").is_none());
    }

    #[test]
    fn settlement_wire_preserves_exact_cost_and_complete_frozen_snapshot() {
        let frozen = execution_params().pricing_snapshot;
        let request = ExecutorSpendFinalizationRequest {
            claim_id: "claim-1".into(),
            receipt: Some(ProviderReceipt {
                cost_basis: Default::default(),
                actual_vendor_cost: crate::provider_contract::ActualVendorCost::new(1, 4, "USD")
                    .unwrap(),
                provider_request_id: "provider-request-1".into(),
                price_model_snapshot: frozen.clone(),
                artifact_reference: "gongbu://execution/execution-1".into(),
            }),
        };
        let wire = serde_json::to_value(request).unwrap();
        assert_eq!(wire["claim_id"], "claim-1");
        assert!(wire.get("agent_id").is_none() && wire.get("operation_key").is_none());
        assert_eq!(
            wire["receipt"]["actual_vendor_cost"],
            json!({"amount":1,"scale":4,"currency":"USD"})
        );
        assert!(wire["receipt"].get("actual_vendor_cost_cents").is_none());
        assert_eq!(wire["receipt"]["price_model_snapshot"], frozen);
        assert_eq!(
            wire["receipt"]["price_model_snapshot"]["components"][0]["quantity"],
            1
        );
    }

    #[test]
    fn resolver_returns_authorization_without_a_configured_agent_binding() {
        let (client, _) = fake_hubu(vec![Some(json!({
            "operation_key":"op-1",
            "reason":"test",
            "spend_auth_token_id":"token-1",
            "decision_id":"decision-1",
            "account_id":"account-1",
            "agent_id":"another-agent",
            "amount_cents":100,
            "currency":"usd",
            "merchant":null,
            "execution_scope":null,
            "task_id":null,
            "lease_profile":"default",
            "status":"available",
            "expires_at":"2099-01-01T00:00:00Z",
            "budget_hold":{
                "hold_id":"hold-1","budget_id":"budget-1","status":"frozen",
                "amount": {"units":"1000000","scale":6,"currency":"usd"},"consumed_amount": {"units":"0","scale":6,"currency":"usd"},
                "frozen_amount": {"units":"1000000","scale":6,"currency":"usd"},"remaining_amount": {"units":"0","scale":6,"currency":"usd"}
            }
        }))]);
        let root = tempdir().unwrap();
        let repository = crate::execution::Repository::open(
            root.path().join("gongbu.sqlite3"),
            crate::redaction::Redactor::default(),
        )
        .unwrap();
        let activities = ProductionHubuActivities::new(client, repository);
        let authorization = activities.resolve_authorization("token-1").unwrap();
        assert_eq!(authorization.agent_id, "another-agent");
    }

    #[test]
    fn migrated_lost_response_retries_the_exact_legacy_receipt_payload() {
        let root = tempdir().unwrap();
        let path = root.path().join("legacy-lost-response.sqlite3");
        let legacy = rusqlite::Connection::open(&path).unwrap();
        legacy
            .execute_batch(&crate::execution::micro_build_schema())
            .unwrap();
        legacy.execute_batch("INSERT INTO executions(execution_id,account_id,operation_key,hubu_authorization_id,hubu_claim_id,hubu_token_reference,authorized_minor,authorized_units,units_scale,authorization_currency,normalized_input_json,input_hash,input_schema_version,target,config_version,provider_config_digest,pricing_snapshot_json,pricing_schema_version,status,created_at,updated_at) VALUES('legacy-reconciliation','account-a','legacy-operation','legacy-token','legacy-claim','legacy-token',100,1000000,6,'USD','{}','hash',1,'image_generation/example/fixture/image-v1','config','legacy-unresolved','{}',1,'reconciliation_required','now','now');
            INSERT INTO provider_attempts(provider_attempt_id,execution_id,provider,provider_request_id,outcome,usage_json,usage_schema_version,provider_amount_minor,provider_currency,actual_vendor_cost_amount,actual_vendor_cost_scale,actual_vendor_cost_currency,started_at,transmission_started_at,completed_at) VALUES('legacy-attempt','legacy-reconciliation','example','provider-before-upgrade','succeeded','{\"images\":1}',1,7,'usd',7,2,'USD','2026-08-05T20:00:10Z','2026-08-05T20:00:10Z','2026-08-05T20:00:20Z');
            INSERT INTO receipts(receipt_id,execution_id,provider_attempt_id,settlement_minor,settlement_units,units_scale,currency,pricing_catalog_version,actual_vendor_cost_amount,actual_vendor_cost_scale,actual_vendor_cost_currency,provider_request_id,pricing_snapshot_json,created_at,transmission_started_at) VALUES('legacy-receipt','legacy-reconciliation','legacy-attempt',7,70000,6,'usd','prices-v2',7,2,'USD','legacy-receipt','{\"provider\":\"example\",\"model\":\"image-v1\",\"unit_price_cents\":100,\"pricing_unit\":\"execution\",\"currency\":\"usd\"}','2026-08-05T20:00:30Z','2026-08-05T20:00:31Z');").unwrap();
        drop(legacy);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let mut original = String::new();
            first.read_to_string(&mut original).unwrap();
            drop(first);
            let (mut settlement, _) = listener.accept().unwrap();
            let mut raw = String::new();
            settlement.read_to_string(&mut raw).unwrap();
            assert!(raw.starts_with("POST /spend/executor/settle "));
            assert!(raw.contains("Authorization: Hubu-Executor synthetic-S\r\n"));
            assert_eq!(
                raw, original,
                "settle retry changed the credential or receipt"
            );
            serde_json::from_str::<serde_json::Value>(raw.split_once("\r\n\r\n").unwrap().1)
                .unwrap()
        });

        let repository =
            crate::execution::Repository::open(&path, crate::redaction::Redactor::default())
                .unwrap();
        let execution = repository.get_execution("legacy-reconciliation").unwrap();
        let activities = ProductionHubuActivities::new(
            HubuClient::new(format!("http://{address}")).with_executor_token(b"synthetic-S"),
            repository,
        );
        activities
            // The µ-profile already stores the historical 7-cent receipt as 70,000µ.
            .settle(&execution, "legacy-receipt", 70_000)
            .expect_err("the fixture drops the retried settlement response");
        let wire = server.join().unwrap();
        // The pre-snapshot execution finalizes by its persisted token: no
        // principal lookup or claim inspection precedes the settlement.
        assert_eq!(wire["claim_id"], "legacy-claim");
        assert!(wire.get("agent_id").is_none() && wire.get("operation_key").is_none());
        assert_eq!(
            wire["receipt"],
            json!({
                "actual_vendor_cost":{"amount":7,"scale":2,"currency":"USD"},
                "provider_request_id":"legacy-receipt",
                "price_model_snapshot":{
                    "provider":"example","model":"image-v1","unit_price_cents":100,
                    "pricing_unit":"execution","currency":"usd"
                },
                "artifact_reference":"gongbu://execution/legacy-reconciliation"
            })
        );
    }

    #[test]
    fn lost_settlement_retries_once_without_inspection() {
        let (client, paths) = fake_hubu(vec![None, None]);
        client
            .settle(&ExecutorSpendFinalizationRequest {
                claim_id: "claim-1".to_string(),
                receipt: Some(ProviderReceipt {
                    cost_basis: Default::default(),
                    actual_vendor_cost:
                        crate::provider_contract::ActualVendorCost::new(500, 2, "USD").unwrap(),
                    provider_request_id: "provider-1".to_string(),
                    price_model_snapshot: json!({
                        "schema_version":2,"provider":"example","model":"image-v1",
                        "catalog_version":"prices-v2","catalog_digest":format!("sha256:{}", "b".repeat(64)),
                        "pricing_rule_id":"image","components":[{"unit":"image","rate_numerator_minor":500,"rate_denominator":1,"quantity":1}],
                        "exact_estimate_numerator":"500","exact_estimate_denominator":"1",
                        "estimated_amount_minor":500,"currency":"USD"
                    }),
                    artifact_reference: "artifact://image-1".to_string(),
                }),
            })
            .expect_err("ambiguous settlement must reach the durable workflow");
        assert_eq!(
            paths.lock().expect("paths").clone(),
            vec!["/spend/executor/settle"; 2]
        );
    }

    fn claim_request() -> ExecutorSpendClaimRequest {
        ExecutorSpendClaimRequest {
            target: "fixture".into(),
            cost_hash: "a".repeat(64),
            spend: ExecutorSpendRequest {
                contract_version: "hubu-spend-executor-v5".to_string(),
                spend_auth_token_id: "token-1".to_string(),
                agent_id: Some("agt_example".to_string()),
                account_id: None,
                amount: ExactAmount::from_units(5_000_000, "USD"),
                merchant: Some("gongbu.image".to_string()),
                execution_scope: None,
                task_id: None,
            },
        }
    }

    type RecordedRequests = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

    /// Fake Hubu that records each request's path and JSON body and drops
    /// the connection without answering.
    fn recording_hubu(requests: usize) -> (HubuClient, RecordedRequests) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind recording Hubu");
        let addr = listener.local_addr().expect("recording Hubu address");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let thread_seen = Arc::clone(&seen);
        thread::spawn(move || {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().expect("accept request");
                let mut raw = String::new();
                stream.read_to_string(&mut raw).expect("read request");
                let path = raw
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("request path")
                    .to_string();
                let body = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1)
                    .expect("JSON request body");
                thread_seen.lock().expect("seen").push((path, body));
            }
        });
        (HubuClient::new(format!("http://{addr}")), seen)
    }

    #[test]
    fn production_activities_claim_by_token_and_finalize_by_claim_id() {
        let (client, seen) = recording_hubu(5);
        let root = tempdir().unwrap();
        let repository = crate::execution::Repository::open(
            root.path().join("gongbu.sqlite3"),
            crate::redaction::Redactor::default(),
        )
        .unwrap();
        let unrecorded = repository.create_execution(&execution_params()).unwrap();
        let mut params = execution_params();
        params.hubu_claim_id = Some("claim-1".into());
        params.hubu_token_reference = crate::execution::HubuTokenReference::new("token-2").unwrap();
        params.hubu_authorization_id = "token-2".into();
        params.operation_key = "operation-2".into();
        let recorded = repository.create_execution(&params).unwrap();
        let activities = ProductionHubuActivities::new(client, repository);
        activities
            .claim(&unrecorded)
            .expect_err("the recording Hubu drops the claim response");
        // A lost claim response is recovered by replaying the claim, so the
        // dropped replay stops the release before it is sent.
        activities
            .release(&unrecorded)
            .expect_err("the recording Hubu drops the claim replay");
        activities
            .release(&recorded)
            .expect_err("the recording Hubu drops the release response");

        let seen = seen.lock().unwrap().clone();
        let paths: Vec<_> = seen.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/spend/executor/claim",
                "/spend/executor/claim",
                "/spend/executor/claim",
                "/spend/executor/claim",
                "/spend/executor/release"
            ]
        );
        for (path, body) in &seen {
            for private in ["operation_key", "agent_id", "executor_execution_id"] {
                assert!(body.get(private).is_none(), "{path} sent {private}: {body}");
            }
        }
        assert_eq!(seen[0].1["spend_auth_token_id"], "token-1");
        assert_eq!(seen[0].1["account_id"], "account-1");
        assert!(seen[..4].iter().all(|(_, body)| body == &seen[0].1));
        assert_eq!(seen[4].1, json!({"claim_id": "claim-1"}));
    }

    /// Use the production HTTP client, claim verifier and workflow against a
    /// scripted Hubu endpoint and a counted FLUX transport and secret provider.
    pub(crate) fn exercise_signed_claim_refusals(
        repository: &crate::execution::Repository,
        create: impl Fn(&str) -> Execution,
        provider: &dyn crate::workflow::ProviderActivities,
        artifacts: &dyn crate::workflow::ArtifactActivities,
    ) {
        use crate::workflow::{ExecutionWorkflow, ProviderAccess};
        use stack_bootstrap::grant::{self, Grant};
        for (case, expected) in [
            ("forged", "authorization_signature_invalid"),
            ("prior_run", "authorization_signature_invalid"),
            ("unsigned", "authorization_signature_invalid"),
            ("tampered", "authorization_signature_invalid"),
            ("expired", "authorization_expired"),
            ("token", "authorization_mismatch"),
            ("account", "authorization_mismatch"),
            ("agent", "authorization_mismatch"),
            ("claim", "authorization_mismatch"),
            ("operation", "authorization_mismatch"),
            ("target", "authorization_mismatch"),
            ("amount", "authorization_mismatch"),
            ("currency", "authorization_mismatch"),
            ("scope", "authorization_mismatch"),
            ("replay", "authorization_replayed"),
            ("recovered", "authorization_signature_invalid"),
            ("validate_down", "hubu_unavailable"),
            ("claim_down", "hubu_unavailable"),
            ("inspect_down", "hubu_unavailable"),
            ("submit_down", "hubu_unavailable"),
            ("poll_down", "hubu_unavailable"),
            ("already_finalized", "hubu_claim_not_active"),
        ] {
            let e = create(case);
            let (hubu, gongbu) = stack_bootstrap::generate().unwrap();
            let (other, rotated) = stack_bootstrap::generate().unwrap();
            let amount = ExactAmount::from_units(e.authorized_units, "usd");
            let expiry = chrono::Utc::now()
                + chrono::Duration::minutes(if case == "expired" { -1 } else { 10 });
            let mut grant = Grant {
                grant_version: String::new(),
                stack_run_id: String::new(),
                nonce: String::new(),
                spend_auth_token_id: e.hubu_authorization_id.clone(),
                claim_id: "claim".into(),
                account_id: e.account_id.clone(),
                agent_id: "agent".into(),
                operation_key: e.operation_key.clone(),
                target: e.target.clone(),
                max_amount: grant::Amount {
                    units: amount.units.clone(),
                    currency: amount.currency.clone(),
                    scale: 6,
                },
                scope_hash: grant::scope_hash(&e.execution_scope, &grants::cost_hash(&e)),
                expires_at: expiry.to_rfc3339(),
            };
            match case {
                "token" => grant.spend_auth_token_id.push('x'),
                "claim" => grant.claim_id.push('x'),
                "account" => grant.account_id.push('x'),
                "agent" => grant.agent_id.push('x'),
                "operation" => grant.operation_key.push('x'),
                "target" => grant.target.push('x'),
                "amount" => grant.max_amount.units = "1".into(),
                "currency" => grant.max_amount.currency = "usdc".into(),
                "scope" => grant.scope_hash = "b".repeat(64),
                _ => {}
            }
            let mut signed = if case == "forged" { &other } else { &hubu }
                .sign_grant(grant)
                .unwrap();
            if case == "tampered" {
                signed.grant.target.push('x');
            }
            if case == "replay" {
                assert!(repository.accept_grant(&e, &signed).unwrap());
            }
            let now = chrono::Utc::now().to_rfc3339();
            let spend = json!({
                "reason":"conformance","spend_auth_token_id":e.hubu_authorization_id,"decision_id":format!("qualification-{case}"),
                "account_id":e.account_id,"agent_id":"agent","amount":amount,"currency":"usd",
                "execution_scope":e.execution_scope,"lease_profile":"default","status":"claimed","expires_at":expiry,
                "budget_hold":{"hold_id":"hold","budget_id":"budget","status":"claimed","amount":amount,
                    "consumed_amount":amount,"remaining_amount":amount,"frozen_amount":amount}
            });
            let mut response = json!({"claim_id":"claim","spend":spend,"lease_profile":"default","status":"claimed",
                "claimed_at":now,"claim_expires_at":expiry,"reconciliation_required":false});
            if case != "unsigned" {
                response["grant"] = json!(signed.grant);
                response["signature"] = json!(signed.signature);
            }
            let mut responses = vec![Some(spend), Some(response.clone())];
            match case {
                "validate_down" => responses.clear(),
                "claim_down" => responses.truncate(1),
                "submit_down" | "recovered" => responses.push(Some(response)),
                "poll_down" => responses.extend([Some(response.clone()), Some(response)]),
                "already_finalized" => {
                    responses.push(Some(response.clone()));
                    response["finalized_at"] = json!(now);
                    responses.push(Some(response));
                }
                _ => {}
            }
            if case.ends_with("_down") {
                responses.extend([None, None]);
            }
            let expected_count = responses.len();
            let (client, paths) = fake_hubu(responses);
            let bridge =
                ProductionHubuActivities::new(client.with_bootstrap(gongbu), repository.clone());
            let new_run = ProductionHubuActivities::new(
                bridge.client.clone().with_bootstrap(rotated),
                repository.clone(),
            );
            let workflow = ExecutionWorkflow {
                repository,
                hubu: if case == "prior_run" {
                    &new_run
                } else {
                    &bridge
                },
                provider,
                artifacts,
            };
            let id = &e.execution_id;
            let done = if case == "poll_down" {
                workflow.preflight_phase(id, &now).unwrap();
                workflow.claim_phase(id, &now).unwrap();
                let active = workflow.validate_claim_phase(id, &now).unwrap();
                bridge
                    .verify_provider_access(&active, ProviderAccess::Submit)
                    .unwrap();
                let attempt = repository.get_provider_attempt_for_execution(id).unwrap();
                repository
                    .begin_provider_transmission(&attempt.provider_attempt_id, &now)
                    .unwrap();
                repository
                    .record_provider_operation(
                        &attempt.provider_attempt_id,
                        &crate::provider_contract::AsyncProviderOperation {
                            provider_request_id: Some("request".into()),
                            provider_operation_id: "accepted".into(),
                            polling_host: "api.bfl.ai".into(),
                            polling_recovery: None,
                            deadline_unix_ms: (chrono::Utc::now() + chrono::Duration::minutes(1))
                                .timestamp_millis(),
                        },
                        &now,
                    )
                    .unwrap();
                workflow.run(id, &now).unwrap()
            } else if case == "recovered" {
                workflow.preflight_phase(id, &now).unwrap();
                workflow.claim_phase(id, &now).unwrap();
                let active = workflow.validate_claim_phase(id, &now).unwrap();
                assert_eq!(active.status, "executing");
                let mut changed = active.clone();
                changed.normalized_input["image_count"] = json!(2);
                assert_eq!(
                    bridge.verify_provider_access(&changed, ProviderAccess::Submit),
                    Err(ActivityError::Proven("authorization_mismatch".into()))
                );
                assert_eq!(
                    new_run.verify_provider_access(&active, ProviderAccess::Poll),
                    Err(ActivityError::Proven("authorization_mismatch".into()))
                );
                ExecutionWorkflow {
                    hubu: &new_run,
                    ..workflow
                }
                .run(id, &now)
                .unwrap()
            } else {
                workflow.run(id, &now).unwrap()
            };
            assert_eq!(paths.lock().unwrap().len(), expected_count, "{case}");
            if matches!(
                case,
                "claim_down" | "inspect_down" | "submit_down" | "poll_down" | "already_finalized"
            ) {
                assert_eq!(done.status, "reconciliation_required", "{case}");
            }
            assert_eq!(done.failure_code.as_deref(), Some(expected), "{case}");
            assert!(done.failure_message_redacted.unwrap().contains("owner"));
        }
    }

    fn fake_hubu(
        responses: Vec<Option<serde_json::Value>>,
    ) -> (HubuClient, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake Hubu");
        let addr = listener.local_addr().expect("fake Hubu address");
        let paths = Arc::new(Mutex::new(Vec::new()));
        let thread_paths = Arc::clone(&paths);
        thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept request");
                let mut raw = String::new();
                stream.read_to_string(&mut raw).expect("read request");
                let path = raw
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("request path")
                    .to_string();
                thread_paths.lock().expect("paths").push(path);
                if let Some(body) = response {
                    let body = body.to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .expect("write response");
                }
            }
        });
        (HubuClient::new(format!("http://{addr}")), paths)
    }
}
