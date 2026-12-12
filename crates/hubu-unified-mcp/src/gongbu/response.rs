use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

use super::AdmissionDiagnostic;

const MCP_SCHEMA_VERSION: u32 = 2;
pub(super) const EXECUTION_V1_SCHEMA_VERSION: u32 = 1;
pub(super) const EXECUTION_V2_SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApiErrorContext {
    General,
    CreateExecutionV2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToolErrorClass {
    Permanent,
    Transient,
    InvalidSuccessfulResponse,
    IdentityConflict,
}

#[derive(Debug)]
pub(super) struct ToolError {
    code: &'static str,
    message: &'static str,
    diagnostic: Option<AdmissionDiagnostic>,
    class: ToolErrorClass,
}

impl ToolError {
    pub(super) fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            diagnostic: None,
            class: ToolErrorClass::Permanent,
        }
    }

    fn with_diagnostic(mut self, diagnostic: Option<AdmissionDiagnostic>) -> Self {
        self.diagnostic = diagnostic;
        self
    }

    pub(super) fn invalid() -> Self {
        Self::new("invalid_request", "tool arguments failed validation")
    }

    pub(super) fn transport() -> Self {
        Self::transient("gongbu_unavailable", "Gongbu could not be reached")
    }

    pub(super) fn upstream(code: &'static str, message: &'static str) -> Self {
        Self::new(code, message)
    }

    pub(super) fn transient(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            diagnostic: None,
            class: ToolErrorClass::Transient,
        }
    }

    pub(super) fn invalid_response() -> Self {
        Self {
            code: "invalid_response",
            message: "Gongbu returned an invalid response",
            diagnostic: None,
            class: ToolErrorClass::InvalidSuccessfulResponse,
        }
    }

    fn identity_conflict(message: &'static str) -> Self {
        Self {
            code: "identity_conflict",
            message,
            diagnostic: None,
            class: ToolErrorClass::IdentityConflict,
        }
    }

    pub(super) fn into_result(self) -> ToolResult {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(diagnostic) = self.diagnostic {
            error["reason_code"] = json!(diagnostic.reason_code());
            error["fields"] = json!(diagnostic.fields());
        }
        ToolResult {
            content: vec![Content::Text {
                text: json!({
                    "schema_version": MCP_SCHEMA_VERSION,
                    "error": error
                })
                .to_string(),
            }],
            is_error: true,
            structured_content: None,
        }
    }

    pub(super) fn code(&self) -> &'static str {
        self.code
    }

    pub(super) fn class(&self) -> ToolErrorClass {
        self.class
    }

    pub(super) fn admission_diagnostic(&self) -> Option<AdmissionDiagnostic> {
        self.diagnostic
    }
}

pub(super) fn api_error(
    status: StatusCode,
    body: Option<&[u8]>,
    context: ApiErrorContext,
) -> ToolError {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(default)]
        schema_version: Option<u32>,
        error: ErrorCode,
    }
    #[derive(Deserialize)]
    struct ErrorCode {
        code: String,
        #[serde(default)]
        reason_code: Option<Value>,
        #[serde(default)]
        fields: Option<Value>,
    }

    let reported = body.and_then(|bytes| serde_json::from_slice::<Envelope>(bytes).ok());
    match (
        status,
        reported.as_ref().map(|value| value.error.code.as_str()),
    ) {
        (StatusCode::BAD_REQUEST, Some("invalid_request")) => {
            let diagnostic = reported
                .as_ref()
                .filter(|reported| {
                    context == ApiErrorContext::CreateExecutionV2
                        && reported.schema_version == Some(2)
                })
                .and_then(|reported| {
                    allowlisted_validation_diagnostic(
                        reported.error.reason_code.as_ref(),
                        reported.error.fields.as_ref(),
                    )
                });
            ToolError::new("invalid_request", "request validation failed")
                .with_diagnostic(diagnostic)
        }
        (StatusCode::SERVICE_UNAVAILABLE, Some("hubu_unavailable"))
            if context == ApiErrorContext::CreateExecutionV2 =>
        {
            ToolError::new("hubu_unavailable", super::HUBU_UNAVAILABLE)
        }
        (StatusCode::SERVICE_UNAVAILABLE, Some("executor_credential_invalid"))
            if context == ApiErrorContext::CreateExecutionV2 =>
        {
            ToolError::new(
                "executor_credential_invalid",
                "Executor credential rejected. Report to the owner and do not retry another way.",
            )
        }
        (StatusCode::UNAUTHORIZED, _) => {
            ToolError::new("unauthorized", "Gongbu rejected operator authentication")
        }
        (StatusCode::FORBIDDEN, _) => ToolError::new("forbidden", "resource access is forbidden"),
        (StatusCode::NOT_FOUND, _) => ToolError::new("not_found", "resource was not found"),
        (StatusCode::CONFLICT, Some("immutable_scope_conflict")) => ToolError::new(
            "immutable_scope_conflict",
            "authorization continuation was already used with different immutable input",
        ),
        (StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY, _) => ToolError::transient(
            "gongbu_unavailable",
            "Gongbu could not complete the request",
        ),
        (StatusCode::TOO_MANY_REQUESTS, _) => {
            ToolError::transient("rate_limited", "Gongbu rate limit exceeded")
        }
        _ if status.is_server_error() => ToolError::transient(
            "gongbu_internal_error",
            "Gongbu could not complete the request",
        ),
        _ => ToolError::new("gongbu_api_error", "Gongbu rejected the request"),
    }
}

fn allowlisted_validation_diagnostic(
    reason_code: Option<&Value>,
    fields: Option<&Value>,
) -> Option<AdmissionDiagnostic> {
    let reason_code = reason_code?.as_str()?;
    let fields = fields?.as_array()?;
    let exactly_matches = |expected: &[&str]| {
        fields.len() == expected.len()
            && fields
                .iter()
                .zip(expected)
                .all(|(reported, expected)| reported.as_str() == Some(*expected))
    };
    match reason_code {
        "target_not_selectable"
            if exactly_matches(AdmissionDiagnostic::TargetIdNotSelectable.fields()) =>
        {
            Some(AdmissionDiagnostic::TargetIdNotSelectable)
        }
        "pricing_selector_not_matched"
            if exactly_matches(AdmissionDiagnostic::PricingSelectorNotMatched.fields()) =>
        {
            Some(AdmissionDiagnostic::PricingSelectorNotMatched)
        }
        "input_artifact_unavailable"
            if exactly_matches(AdmissionDiagnostic::InputArtifactUnavailable.fields()) =>
        {
            Some(AdmissionDiagnostic::InputArtifactUnavailable)
        }
        _ => None,
    }
}

pub(super) fn text_result(value: &impl Serialize) -> ToolResult {
    ToolResult {
        content: vec![Content::Text {
            text: serde_json::to_string(value).expect("response serializes"),
        }],
        is_error: false,
        structured_content: None,
    }
}

pub(super) fn execution_target_catalog_result(
    response: ExecutionTargetCatalogResponse,
) -> Result<ToolResult, ToolError> {
    let mut ids = BTreeSet::new();
    let valid = response.schema_version == EXECUTION_V2_SCHEMA_VERSION
        && response.targets.iter().all(|target| {
            valid_target_id(&target.target_id)
                && ids.insert(target.target_id.clone())
                && !target.workload_type.is_empty()
                && !target.provider.is_empty()
                && !target.model.is_empty()
                && target.execution_scope.validate()
                && target
                    .image_sizes
                    .iter()
                    .all(|size| matches!(size.as_str(), "768sq" | "1k" | "1.5k" | "2k" | "4k"))
                && target.image_sizes.windows(2).all(|pair| pair[0] < pair[1])
                && !target.pricing.is_empty()
                && target.pricing.iter().all(|price| {
                    !price.rule_id.is_empty()
                        && price.currency.len() == 3
                        && price.currency.bytes().all(|byte| byte.is_ascii_uppercase())
                        && price.selector.as_ref().is_none_or(|selector| {
                            target.image_sizes.contains(&selector.image_size)
                        })
                        && !price.components.is_empty()
                        && price.components.iter().all(|component| {
                            matches!(
                                component.unit.as_str(),
                                "image"
                                    | "input_token"
                                    | "output_token"
                                    | "megapixel"
                                    | "additional_megapixel"
                                    | "input_image"
                                    | "input_megapixel"
                            ) && component.rate_numerator_minor >= 0
                                && component.rate_denominator > 0
                        })
                })
                && target.output_sizes.iter().all(|size| {
                    !size.when.is_empty()
                        && size
                            .when
                            .iter()
                            .all(|(name, value)| !name.is_empty() && !value.is_empty())
                        && size.width > 0
                        && size.height > 0
                })
                && target.megapixels.as_ref().is_none_or(|rule| {
                    matches!(rule.rounding.as_str(), "floor" | "ceil" | "nearest")
                        && rule.pixels_per_megapixel > 0
                        && rule.minimum > 0
                        && !target.output_sizes.is_empty()
                })
                && target.input_images.as_ref().is_none_or(|images| {
                    !images.parameter.is_empty() && 1 <= images.min && images.min <= images.max
                })
                && target.input_megapixels.as_ref().is_none_or(|rule| {
                    rule.single_image_ceiling > 0
                        && rule.per_image_when_several > 0
                        && target.input_images.is_some()
                })
        });
    if !valid {
        return Err(ToolError::invalid_response());
    }
    let structured = serde_json::to_value(&response).map_err(|_| ToolError::invalid_response())?;
    Ok(ToolResult {
        content: vec![Content::Text {
            text: serde_json::to_string(&response).map_err(|_| ToolError::invalid_response())?,
        }],
        is_error: false,
        structured_content: Some(structured),
    })
}

/// The operator's reference images: each must carry exactly the pinned token
/// an edit sends for it, so an agent can copy it into `input_images`.
pub(super) fn reference_images_result(
    response: ReferenceImagesResponse,
) -> Result<ToolResult, ToolError> {
    let hex = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let mut names = BTreeSet::new();
    let valid = response.schema_version == 1
        && (response.configured || response.images.is_empty())
        && response.images.iter().all(|image| {
            !image.name.is_empty()
                && !image.name.starts_with('/')
                && !image
                    .name
                    .split('/')
                    .any(|part| part.is_empty() || part.starts_with('.'))
                && names.insert(image.name.clone())
                && hex(&image.sha256)
                && image.reference == format!("reference:{}@sha256:{}", image.name, image.sha256)
                && matches!(image.media_type.as_str(), "image/png" | "image/jpeg")
                && image.size_bytes > 0
                && image.width > 0
                && image.height > 0
        });
    if !valid {
        return Err(ToolError::invalid_response());
    }
    let structured = serde_json::to_value(&response).map_err(|_| ToolError::invalid_response())?;
    Ok(ToolResult {
        content: vec![Content::Text {
            text: serde_json::to_string(&response).map_err(|_| ToolError::invalid_response())?,
        }],
        is_error: false,
        structured_content: Some(structured),
    })
}

fn valid_target_id(value: &str) -> bool {
    value
        .strip_prefix("gongbu:target:v1:")
        .is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        })
}

pub(super) fn execution_result(
    response: ExecutionResponse,
    expected: Option<&crate::operation_registry::GongbuContinuation>,
    requested_execution_id: Option<&str>,
    expected_schema_version: u32,
) -> Result<(ToolResult, crate::operation_registry::GongbuLifecycle), ToolError> {
    if expected.is_some_and(|expected| expected.auth_token_id != response.spend_auth_token_id) {
        return Err(ToolError::identity_conflict(
            "Gongbu returned an execution for a different authorization continuation",
        ));
    }
    if requested_execution_id.is_some_and(|execution_id| execution_id != response.execution_id)
        || expected
            .and_then(|expected| expected.execution_id.as_deref())
            .is_some_and(|execution_id| execution_id != response.execution_id)
    {
        return Err(ToolError::identity_conflict(
            "Gongbu returned a conflicting execution identity",
        ));
    }
    if response.schema_version != expected_schema_version
        || !valid_execution_id(&response.execution_id)
        || !valid_execution_status(&response.status)
        || response.recovery.as_ref().is_some_and(|value| {
            response.status != "reconciliation_required"
                || !valid_recovery_projection(value, &response.execution_id)
        })
    {
        return Err(ToolError::invalid_response());
    }
    let lifecycle = crate::operation_registry::GongbuLifecycle {
        execution_id: response.execution_id.clone(),
        spend_auth_token_id: response.spend_auth_token_id.clone(),
        status: response.status.clone(),
        outcome: response.outcome.clone(),
    };
    let timing = response.timing();
    let provider_transport = response.provider_transport();
    let public = PublicExecutionResponse {
        schema_version: response.schema_version,
        execution_id: response.execution_id,
        operation_handle: expected.map(|expected| expected.operation_handle.clone()),
        status: response.status,
        artifact_outcome: response.artifact_outcome,
        settlement_outcome: response.settlement_outcome,
        outcome: response.outcome,
        failure: response.failure,
        authorization: response.authorization,
        created_at: response.created_at,
        updated_at: response.updated_at,
        started_at: response.started_at,
        completed_at: response.completed_at,
        timing,
        provider_transport,
        recovery: response.recovery,
    };
    let mut public = serde_json::to_value(public).expect("public execution response serializes");
    scrub_private_projection(&mut public);
    Ok((text_result(&public), lifecycle))
}

fn valid_recovery_projection(value: &RecoveryProjection, execution_id: &str) -> bool {
    value.schema_version == 1
        && valid_execution_id(&value.execution_id)
        && value.execution_id == execution_id
        && valid_provider_evidence_id(&value.provider_attempt_id)
        && value
            .provider_request_id
            .as_deref()
            .is_none_or(valid_provider_evidence_id)
        && valid_provider_evidence_id(&value.provider_operation_id)
        && value
            .hubu_claim_id
            .as_deref()
            .is_none_or(valid_provider_evidence_id)
        && safe_recovery_token(&value.provider, 64)
        && safe_recovery_token(&value.target, 128)
        && safe_recovery_token(&value.model, 128)
        && safe_recovery_token(&value.credential_binding.provider_config_version, 128)
        && valid_sha256(&value.credential_binding.provider_config_digest)
        && value.polling.validate()
        && value
            .submitted_at
            .as_deref()
            .is_none_or(valid_recovery_timestamp)
        && value
            .checkpointed_at
            .as_deref()
            .is_none_or(valid_recovery_timestamp)
        && valid_recovery_timestamp(&value.last_transition_at)
        && value.last_confirmed_step == "provider_operation_checkpointed"
        && value.guidance.provider_outcome_ambiguous
        && value.guidance.billing_may_have_occurred
        && value.guidance.do_not_resubmit
        && value.guidance.recover_first
        && value.guidance.artifact_urls_may_expire
        && matches!(
            value.guidance.action.as_str(),
            "update_policy_then_reinspect" | "contact_provider_support"
        )
}

fn safe_recovery_token(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'-' | b'_' | b'.' | b'/' | b':')
        })
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 71
        && value.starts_with("sha256:")
        && value[7..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn valid_recovery_timestamp(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.is_ascii()
        && chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

fn valid_provider_evidence_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.trim() == value
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn valid_execution_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_execution_status(status: &str) -> bool {
    matches!(
        status,
        "pending"
            | "preflighting"
            | "claimed"
            | "executing"
            | "settling"
            | "succeeded"
            | "released"
            | "failed"
            | "reconciliation_required"
    )
}

pub(super) fn artifact_result(
    artifact_id: String,
    media_type: String,
    bytes: Vec<u8>,
) -> ToolResult {
    let metadata = json!({
        "schema_version": 1,
        "artifact_id": artifact_id,
        "media_type": media_type,
        "size_bytes": bytes.len(),
        "sha256": format!("sha256:{:x}", Sha256::digest(&bytes)),
        "encoding": "base64"
    });
    ToolResult {
        content: vec![
            Content::Text {
                text: serde_json::to_string(&metadata).expect("metadata serializes"),
            },
            Content::Image {
                data: BASE64.encode(bytes),
                mime_type: media_type,
            },
        ],
        is_error: false,
        structured_content: None,
    }
}

pub(super) fn scrub_artifact_metadata(response: &mut ArtifactListResponse) {
    for artifact in &mut response.artifacts {
        scrub_metadata(&mut artifact.metadata);
    }
}

fn scrub_metadata(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.retain(|key, _| {
                let key = key.to_ascii_lowercase();
                !key.contains("storage_key")
                    && !key.contains("storage_path")
                    && key != "operation_key"
                    && key != "path"
                    && !key.ends_with("_path")
            });
            for (key, value) in object {
                let key = key.to_ascii_lowercase();
                if ["token", "secret", "credential", "authorization", "header"]
                    .iter()
                    .any(|needle| key.contains(needle))
                {
                    *value = Value::String("[REDACTED]".into());
                } else {
                    scrub_metadata(value);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(scrub_metadata),
        Value::String(text) => scrub_private_text(text, None),
        _ => {}
    }
}

fn scrub_private_text(text: &mut String, private_operation_key: Option<&str>) {
    if let Some(operation_key) = private_operation_key {
        *text = text.replace(operation_key, "<private operation redacted>");
    }
    if text.contains("hubu:operation:v1:") {
        *text = "<private operation redacted>".into();
    }
}

/// Gongbu never learns the router's private operation key under v4.4; this
/// remains a defence in depth against any operation-key field or value.
fn scrub_private_projection(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.retain(|key, _| key != "operation_key");
            object.values_mut().for_each(scrub_private_projection);
        }
        Value::Array(values) => values.iter_mut().for_each(scrub_private_projection),
        Value::String(text) => scrub_private_text(text, None),
        _ => {}
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Money {
    amount_minor: i64,
    currency: String,
    /// The exact authorization in micro-units, from Gongbu v0.2.4 onward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    amount_units: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryProjection {
    schema_version: u32,
    execution_id: String,
    provider_attempt_id: String,
    provider_request_id: Option<String>,
    provider_operation_id: String,
    hubu_claim_id: Option<String>,
    provider: String,
    target: String,
    model: String,
    credential_binding: RecoveryCredentialBinding,
    polling: RecoveryPollingContext,
    submitted_at: Option<String>,
    checkpointed_at: Option<String>,
    last_transition_at: String,
    last_confirmed_step: String,
    guidance: RecoveryGuidance,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryCredentialBinding {
    provider_config_version: String,
    provider_config_digest: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryPollingContext {
    schema_version: u32,
    policy_version: String,
    scheme: Option<String>,
    normalized_host: Option<String>,
    explicit_port: Option<u16>,
    endpoint_shape: String,
    query_keys: Vec<String>,
    url_fingerprint: String,
    validation_reason: Option<String>,
}

impl RecoveryPollingContext {
    fn validate(&self) -> bool {
        self.schema_version == 1
            && safe_recovery_token(&self.policy_version, 64)
            && self
                .scheme
                .as_deref()
                .is_none_or(|value| safe_recovery_token(value, 16))
            && self
                .normalized_host
                .as_deref()
                .is_none_or(|value| safe_recovery_token(value, 253))
            && safe_recovery_token(&self.endpoint_shape, 64)
            && self.query_keys.len() <= 8
            && self
                .query_keys
                .iter()
                .all(|value| safe_recovery_token(value, 64))
            && valid_sha256(&self.url_fingerprint)
            && self.validation_reason.as_deref().is_none_or(|reason| {
                matches!(
                    reason,
                    "polling_url_unavailable"
                        | "url_too_long"
                        | "non_ascii_url"
                        | "encoded_host"
                        | "malformed_url"
                        | "scheme_not_https"
                        | "userinfo_present"
                        | "explicit_port_present"
                        | "fragment_present"
                        | "host_not_allowlisted"
                        | "path_contract_mismatch"
                        | "query_contract_mismatch"
                        | "operation_id_mismatch"
                )
            })
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryGuidance {
    provider_outcome_ambiguous: bool,
    billing_may_have_occurred: bool,
    do_not_resubmit: bool,
    recover_first: bool,
    artifact_urls_may_expire: bool,
    action: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum LifecycleOutcome {
    Succeeded,
    Failed,
    Ambiguous,
    Released,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct ExecutionResponse {
    schema_version: u32,
    execution_id: String,
    spend_auth_token_id: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact_outcome: Option<LifecycleOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    settlement_outcome: Option<LifecycleOutcome>,
    outcome: Option<String>,
    failure: Option<FailureResponse>,
    authorization: Money,
    created_at: String,
    updated_at: String,
    started_at: Option<String>,
    completed_at: Option<String>,
    #[serde(default)]
    timing: ExecutionTiming,
    #[serde(default)]
    provider_transport: Option<ProviderTransport>,
    #[serde(default)]
    recovery: Option<RecoveryProjection>,
}

impl ExecutionResponse {
    pub(super) fn timing(&self) -> ExecutionTiming {
        let timing = &self.timing;
        let arithmetic_is_valid = match (
            timing.execution_total_ms,
            timing.provider_interaction_ms,
            timing.non_provider_ms,
        ) {
            (Some(total), Some(provider), non_provider) => total
                .checked_sub(provider)
                .is_some_and(|expected| non_provider == Some(expected)),
            (_, _, None) => true,
            (_, _, Some(_)) => false,
        };
        if timing.schema_version == 1 && timing.scope == "gongbu_execution" && arithmetic_is_valid {
            timing.clone()
        } else {
            ExecutionTiming::default()
        }
    }

    pub(super) fn provider_transport(&self) -> Option<ProviderTransport> {
        self.provider_transport
            .as_ref()
            .filter(|transport| {
                transport.schema_version == 1
                    && transport.poll_count <= i64::MAX.unsigned_abs()
                    && transport.artifact_fetch_count <= i64::MAX.unsigned_abs()
            })
            .cloned()
    }
}

#[derive(Debug, Serialize)]
struct PublicExecutionResponse {
    schema_version: u32,
    execution_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_handle: Option<String>,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact_outcome: Option<LifecycleOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    settlement_outcome: Option<LifecycleOutcome>,
    outcome: Option<String>,
    failure: Option<FailureResponse>,
    authorization: Money,
    created_at: String,
    updated_at: String,
    started_at: Option<String>,
    completed_at: Option<String>,
    timing: ExecutionTiming,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_transport: Option<ProviderTransport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery: Option<RecoveryProjection>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderTransport {
    pub(crate) schema_version: u32,
    pub(crate) poll_count: u64,
    pub(crate) artifact_fetch_count: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ExecutionTiming {
    #[serde(default)]
    pub(crate) schema_version: u32,
    #[serde(default)]
    pub(crate) scope: String,
    #[serde(default)]
    pub(crate) execution_total_ms: Option<u64>,
    #[serde(default)]
    pub(crate) provider_interaction_ms: Option<u64>,
    #[serde(default)]
    pub(crate) non_provider_ms: Option<u64>,
}

impl Default for ExecutionTiming {
    fn default() -> Self {
        Self {
            schema_version: 1,
            scope: "gongbu_execution".into(),
            execution_total_ms: None,
            provider_interaction_ms: None,
            non_provider_ms: None,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct FailureResponse {
    code: String,
    message: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct ArtifactListResponse {
    schema_version: u32,
    execution_id: String,
    artifacts: Vec<ArtifactResponse>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReferenceImagesResponse {
    schema_version: u32,
    configured: bool,
    images: Vec<ReferenceImageResponse>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReferenceImageResponse {
    name: String,
    reference: String,
    sha256: String,
    media_type: String,
    size_bytes: u64,
    width: u32,
    height: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExecutionTargetCatalogResponse {
    schema_version: u32,
    targets: Vec<ExecutionTargetResponse>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetResponse {
    target_id: String,
    workload_type: String,
    provider: String,
    model: String,
    execution_scope: ExecutionTargetScope,
    image_sizes: Vec<String>,
    pricing: Vec<ExecutionTargetPricing>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    output_sizes: Vec<ExecutionTargetOutputSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    megapixels: Option<ExecutionTargetMegapixels>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_images: Option<ExecutionTargetInputImages>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_megapixels: Option<ExecutionTargetInputMegapixels>,
}

/// How an image-edit target counts the billed megapixels of its input images.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetInputMegapixels {
    single_image_ceiling: u32,
    per_image_when_several: u32,
}

/// The input parameter an image-edit target takes artifact IDs in.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetInputImages {
    parameter: String,
    min: i64,
    max: i64,
}

/// One certified output size: the image a target returns for these input values.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetOutputSize {
    when: std::collections::BTreeMap<String, String>,
    width: u32,
    height: u32,
}

/// How a megapixel-priced target counts billed megapixels per image.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetMegapixels {
    rounding: String,
    pixels_per_megapixel: u64,
    minimum: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetScope {
    schema_version: u32,
    provider: String,
    executor: String,
    capability: String,
    billing_merchant: String,
}

impl ExecutionTargetScope {
    fn validate(&self) -> bool {
        self.schema_version == 1
            && [
                &self.provider,
                &self.executor,
                &self.capability,
                &self.billing_merchant,
            ]
            .iter()
            .all(|identity| !identity.is_empty())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetPricing {
    rule_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selector: Option<ExecutionTargetPricingSelector>,
    currency: String,
    components: Vec<ExecutionTargetPriceComponent>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetPricingSelector {
    image_size: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExecutionTargetPriceComponent {
    unit: String,
    rate_numerator_minor: i64,
    rate_denominator: i64,
}

#[derive(Debug, Deserialize, Serialize)]
struct ArtifactResponse {
    artifact_id: String,
    execution_id: String,
    kind: String,
    media_type: String,
    size_bytes: i64,
    sha256: String,
    metadata: Value,
    metadata_schema_version: i64,
    created_at: String,
}

#[derive(Debug, Serialize)]
pub(super) struct ToolResult {
    content: Vec<Content>,
    #[serde(rename = "isError")]
    is_error: bool,
    #[serde(rename = "structuredContent", skip_serializing_if = "Option::is_none")]
    structured_content: Option<Value>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Content {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operation_registry::GongbuContinuation;

    fn execution() -> ExecutionResponse {
        ExecutionResponse {
            artifact_outcome: None,
            settlement_outcome: None,
            schema_version: EXECUTION_V2_SCHEMA_VERSION,
            execution_id: "exec-1".into(),
            spend_auth_token_id: "token-1".into(),
            status: "executing".into(),
            outcome: None,
            failure: None,
            authorization: Money {
                amount_units: None,
                amount_minor: 25,
                currency: "USD".into(),
            },
            created_at: "now".into(),
            updated_at: "now".into(),
            started_at: None,
            completed_at: None,
            timing: ExecutionTiming::default(),
            provider_transport: Some(ProviderTransport {
                schema_version: 1,
                poll_count: 2,
                artifact_fetch_count: 1,
            }),
            recovery: None,
        }
    }

    fn continuation(execution_id: Option<&str>) -> GongbuContinuation {
        GongbuContinuation {
            auth_token_id: "token-1".into(),
            operation_handle: "hubu:public-operation:v1:test".into(),
            execution_id: execution_id.map(str::to_owned),
        }
    }

    fn result_error(
        result: Result<(ToolResult, crate::operation_registry::GongbuLifecycle), ToolError>,
    ) -> ToolError {
        match result {
            Ok(_) => panic!("execution response unexpectedly passed validation"),
            Err(error) => error,
        }
    }

    fn result_json(result: ToolResult) -> Value {
        let Content::Text { text } = &result.content[0] else {
            panic!("execution result must begin with JSON text")
        };
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn semantic_execution_response_failures_are_classified_before_persistence() {
        let mut wrong_schema = execution();
        wrong_schema.schema_version = 99;
        let mut invalid_id = execution();
        invalid_id.execution_id = "bad/execution".into();
        let mut unknown_status = execution();
        unknown_status.status = "future_status".into();

        for response in [wrong_schema, invalid_id, unknown_status] {
            let error = result_error(execution_result(
                response,
                Some(&continuation(None)),
                None,
                EXECUTION_V2_SCHEMA_VERSION,
            ));
            assert_eq!(error.code(), "invalid_response");
            assert_eq!(error.class(), ToolErrorClass::InvalidSuccessfulResponse);
        }
    }

    #[test]
    fn execution_identity_conflicts_remain_permanent_and_fail_closed() {
        let mut wrong_operation = execution();
        wrong_operation.spend_auth_token_id = "another-token".into();
        let error = result_error(execution_result(
            wrong_operation,
            Some(&continuation(None)),
            None,
            EXECUTION_V2_SCHEMA_VERSION,
        ));
        assert_eq!(error.code(), "identity_conflict");
        assert_eq!(error.class(), ToolErrorClass::IdentityConflict);

        let mut wrong_execution = execution();
        wrong_execution.schema_version = EXECUTION_V1_SCHEMA_VERSION;
        wrong_execution.execution_id = "another-execution".into();
        let error = result_error(execution_result(
            wrong_execution,
            Some(&continuation(Some("exec-1"))),
            Some("exec-1"),
            EXECUTION_V1_SCHEMA_VERSION,
        ));
        assert_eq!(error.code(), "identity_conflict");
        assert_eq!(error.class(), ToolErrorClass::IdentityConflict);
    }

    #[test]
    fn additive_execution_response_fields_remain_forward_compatible() {
        let mut value = serde_json::to_value(execution()).unwrap();
        value["future_additive_field"] = json!({"safe":true});
        let response: ExecutionResponse = serde_json::from_value(value).unwrap();
        let (_, lifecycle) = execution_result(
            response,
            Some(&continuation(None)),
            None,
            EXECUTION_V2_SCHEMA_VERSION,
        )
        .unwrap();
        assert_eq!(lifecycle.execution_id, "exec-1");
        assert_eq!(lifecycle.status, "executing");
    }

    #[test]
    fn validated_gongbu_timing_is_projected_without_private_boundaries() {
        let mut response = execution();
        response.timing = ExecutionTiming {
            schema_version: 1,
            scope: "gongbu_execution".into(),
            execution_total_ms: Some(4_000),
            provider_interaction_ms: Some(3_500),
            non_provider_ms: Some(500),
        };
        let (result, _) = execution_result(
            response,
            Some(&continuation(None)),
            None,
            EXECUTION_V2_SCHEMA_VERSION,
        )
        .unwrap();
        let public = result_json(result);
        assert_eq!(public["timing"]["schema_version"], 1);
        assert_eq!(public["timing"]["scope"], "gongbu_execution");
        assert_eq!(public["timing"]["execution_total_ms"], 4_000);
        assert_eq!(public["timing"]["provider_interaction_ms"], 3_500);
        assert_eq!(public["timing"]["non_provider_ms"], 500);
        assert_eq!(public["provider_transport"]["schema_version"], 1);
        assert_eq!(public["provider_transport"]["poll_count"], 2);
        assert_eq!(public["provider_transport"]["artifact_fetch_count"], 1);
        assert!(public["timing"].get("transmission_started_at").is_none());
        assert!(public.get("operation_key").is_none());
    }

    #[test]
    fn reconciliation_projects_sanitized_recovery_first_guidance() {
        let mut response = execution();
        response.status = "reconciliation_required".into();
        response.recovery = Some(
            serde_json::from_value(json!({
                "schema_version": 1,
                "execution_id": "exec-1",
                "provider_attempt_id": "attempt-1",
                "provider_request_id": "request-1",
                "provider_operation_id": "provider-op-1",
                "hubu_claim_id": "claim-1",
                "provider": "flux",
                "target": "flux-2-pro",
                "model": "flux-2-pro",
                "credential_binding": {
                    "provider_config_version": "v1",
                    "provider_config_digest": format!("sha256:{}", "a".repeat(64))
                },
                "polling": {
                    "schema_version": 1,
                    "policy_version": "bfl-polling-origin-v2",
                    "scheme": "https",
                    "normalized_host": "api.future.bfl.ai",
                    "explicit_port": null,
                    "endpoint_shape": "v1/get_result",
                    "query_keys": ["id"],
                    "url_fingerprint": format!("sha256:{}", "b".repeat(64)),
                    "validation_reason": "host_not_allowlisted"
                },
                "submitted_at": "2026-09-03T21:00:00Z",
                "checkpointed_at": "2026-09-03T21:00:01Z",
                "last_transition_at": "2026-09-03T21:00:02Z",
                "last_confirmed_step": "provider_operation_checkpointed",
                "guidance": {
                    "provider_outcome_ambiguous": true,
                    "billing_may_have_occurred": true,
                    "do_not_resubmit": true,
                    "recover_first": true,
                    "artifact_urls_may_expire": true,
                    "action": "update_policy_then_reinspect"
                }
            }))
            .unwrap(),
        );
        let (result, _) = execution_result(
            response,
            Some(&continuation(None)),
            None,
            EXECUTION_V2_SCHEMA_VERSION,
        )
        .unwrap();
        let public = result_json(result);
        assert_eq!(public["recovery"]["provider_operation_id"], "provider-op-1");
        assert_eq!(public["recovery"]["guidance"]["do_not_resubmit"], true);
        assert_eq!(
            public["recovery"]["polling"]["validation_reason"],
            "host_not_allowlisted"
        );
        assert!(public.get("operation_key").is_none());
        let encoded = public.to_string();
        for forbidden in ["https://", "signed_url", "storage_path", "raw_body"] {
            assert!(!encoded.contains(forbidden));
        }
    }

    #[test]
    fn reconciliation_rejects_unknown_recovery_fields() {
        let mut encoded = serde_json::to_value(execution()).unwrap();
        encoded["status"] = json!("reconciliation_required");
        encoded["recovery"] = json!({
            "schema_version": 1,
            "execution_id": "exec-1",
            "provider_attempt_id": "attempt-1",
            "provider_request_id": "request-1",
            "provider_operation_id": "provider-op-1",
            "hubu_claim_id": "claim-1",
            "provider": "flux",
            "target": "flux-2-pro",
            "model": "flux-2-pro",
            "credential_binding": {
                "provider_config_version": "v1",
                "provider_config_digest": format!("sha256:{}", "a".repeat(64))
            },
            "polling": {
                "schema_version": 1,
                "policy_version": "bfl-polling-origin-v2",
                "scheme": "https",
                "normalized_host": "api.future.bfl.ai",
                "explicit_port": null,
                "endpoint_shape": "v1/get_result",
                "query_keys": ["id"],
                "url_fingerprint": format!("sha256:{}", "b".repeat(64)),
                "validation_reason": "host_not_allowlisted"
            },
            "submitted_at": "2026-09-03T21:00:00Z",
            "checkpointed_at": "2026-09-03T21:00:01Z",
            "last_transition_at": "2026-09-03T21:00:02Z",
            "last_confirmed_step": "provider_operation_checkpointed",
            "guidance": {
                "provider_outcome_ambiguous": true,
                "billing_may_have_occurred": true,
                "do_not_resubmit": true,
                "recover_first": true,
                "artifact_urls_may_expire": true,
                "action": "update_policy_then_reinspect"
            },
            "debug": "x-key secret"
        });

        assert!(serde_json::from_value::<ExecutionResponse>(encoded).is_err());
    }

    #[test]
    fn reconciliation_rejects_recovery_for_another_execution() {
        let mut response = execution();
        response.status = "reconciliation_required".into();
        response.recovery = Some(
            serde_json::from_value(json!({
                "schema_version": 1,
                "execution_id": "exec-other",
                "provider_attempt_id": "attempt-1",
                "provider_request_id": "request-1",
                "provider_operation_id": "provider-op-1",
                "hubu_claim_id": "claim-1",
                "provider": "flux",
                "target": "flux-2-pro",
                "model": "flux-2-pro",
                "credential_binding": {
                    "provider_config_version": "v1",
                    "provider_config_digest": format!("sha256:{}", "a".repeat(64))
                },
                "polling": {
                    "schema_version": 1,
                    "policy_version": "bfl-polling-origin-v2",
                    "scheme": "https",
                    "normalized_host": "api.future.bfl.ai",
                    "explicit_port": null,
                    "endpoint_shape": "v1/get_result",
                    "query_keys": ["id"],
                    "url_fingerprint": format!("sha256:{}", "b".repeat(64)),
                    "validation_reason": "host_not_allowlisted"
                },
                "submitted_at": "2026-09-03T21:00:00Z",
                "checkpointed_at": "2026-09-03T21:00:01Z",
                "last_transition_at": "2026-09-03T21:00:02Z",
                "last_confirmed_step": "provider_operation_checkpointed",
                "guidance": {
                    "provider_outcome_ambiguous": true,
                    "billing_may_have_occurred": true,
                    "do_not_resubmit": true,
                    "recover_first": true,
                    "artifact_urls_may_expire": true,
                    "action": "update_policy_then_reinspect"
                }
            }))
            .unwrap(),
        );

        let error = result_error(execution_result(
            response,
            Some(&continuation(None)),
            None,
            EXECUTION_V2_SCHEMA_VERSION,
        ));
        assert_eq!(error.code(), "invalid_response");
    }

    #[test]
    fn absent_or_inconsistent_timing_is_safely_unavailable() {
        let mut legacy = serde_json::to_value(execution()).unwrap();
        legacy.as_object_mut().unwrap().remove("timing");
        legacy.as_object_mut().unwrap().remove("provider_transport");
        let legacy: ExecutionResponse = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.timing(), ExecutionTiming::default());
        assert_eq!(legacy.provider_transport(), None);

        let mut inconsistent = execution();
        inconsistent.timing = ExecutionTiming {
            schema_version: 1,
            scope: "gongbu_execution".into(),
            execution_total_ms: Some(3_000),
            provider_interaction_ms: Some(3_500),
            non_provider_ms: None,
        };
        assert_eq!(inconsistent.timing(), ExecutionTiming::default());

        inconsistent.timing.scope = "router_polling".into();
        assert_eq!(inconsistent.timing(), ExecutionTiming::default());

        inconsistent
            .provider_transport
            .as_mut()
            .unwrap()
            .schema_version = 99;
        assert_eq!(inconsistent.provider_transport(), None);

        let mut out_of_range = execution();
        out_of_range.provider_transport.as_mut().unwrap().poll_count = u64::MAX;
        assert_eq!(out_of_range.provider_transport(), None);
    }
}
