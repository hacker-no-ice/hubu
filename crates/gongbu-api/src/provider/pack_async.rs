//! The async submit-and-poll engine: one reviewed implementation for providers
//! that accept a job and are polled for the result, driven by a provider pack.
//!
//! It submits once, checkpoints the job (host, job ID, request ID and the
//! absolute deadline) before polling, and resumes read-only polling from that
//! checkpoint after a restart without resubmitting or extending the deadline.
//! Holds are the frozen price times the requested units; settlement uses the
//! same frozen price, with the durable job ID as evidence. Only failures proven
//! before transmission, a definitive 4xx at submission, or a provider status
//! the pack declares as a refusal release the claim. Everything else after the
//! provider may have accepted the job goes to reconciliation.

use super::{
    bfl_rejection::{safe_request_id, SubmissionRejection},
    contract::{
        AdapterCapabilities, AdapterOutcome, AdapterSubmission, AsyncProviderOperation,
        ContractError, InputImageSource, NoInputImages, NoopProviderTransportObserver,
        NormalizedRequest, PollingRecoveryContext, ProviderAdapter, ProviderFailure, ProviderPhase,
        ProviderTransportInteraction, ProviderTransportObserver, INPUT_ARTIFACT_UNAVAILABLE,
    },
    http_kernel::InvocationDeadline,
    pack::{safe_job_id, select_path, Evidence, JobState, Pack, PollSpec, ProviderResponse},
    pack_sync::{
        EngineDownloads, ReqwestSyncTransport, SyncTransport, TransportFailure, TransportResponse,
    },
    targets::ProviderConfigVersion,
};
use crate::{redaction::Redactor, secrets::ProviderSecret};
use reqwest::Url;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{sync::Arc, thread, time::Duration};

pub const ENGINE_ID: &str = "async_poll";
const POLLING_POLICY_VERSION: &str = "pack-poll-v1";
const MAX_POLLING_URL_BYTES: usize = 4096;

pub struct AsyncPollEngine<T = ReqwestSyncTransport> {
    pack: Arc<Pack>,
    model: String,
    transport: T,
    max_artifact_bytes: usize,
    #[cfg(test)]
    poll_interval: Option<Duration>,
}

impl AsyncPollEngine<ReqwestSyncTransport> {
    pub fn from_target(
        target: &ProviderConfigVersion,
        pack: &Arc<Pack>,
        max_artifact_bytes: u64,
    ) -> Result<Self, ContractError> {
        Self::new(
            pack.clone(),
            &target.model,
            ReqwestSyncTransport {
                read_submission_rejection: pack.provider() == "flux",
            },
            max_artifact_bytes,
        )
    }
}

fn reconcile(code: &str, phase: ProviderPhase, evidence: &Evidence) -> ProviderFailure {
    ProviderFailure::reconcile(code.to_owned(), phase)
        .with_evidence(evidence.request_id.clone(), evidence.operation_id.clone())
}

fn release(code: &str, phase: ProviderPhase, evidence: &Evidence) -> ProviderFailure {
    ProviderFailure::release(code.to_owned(), phase)
        .with_evidence(evidence.request_id.clone(), evidence.operation_id.clone())
}

/// The engine-owned failure code for an HTTP rejection.
fn rejection_code(status: u16) -> &'static str {
    match status {
        401 => "provider_authentication_failed",
        402 => "provider_insufficient_credit",
        403 => "provider_permission_denied",
        429 => "provider_rate_limited",
        _ => "provider_rejected",
    }
}

/// Omit credential-bearing provider identifiers instead of changing their
/// identity. Check encoded renderings and ASCII case folds as well, because
/// provider-controlled values may canonicalize the credential's case.
fn secret_free_id(value: Option<String>, secret: &ProviderSecret) -> Option<String> {
    let folded_secret = secret
        .expose()
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect::<Vec<_>>();
    let redactor = Redactor::new([secret.expose(), folded_secret.as_slice()]);
    value.filter(|value| {
        !redactor.contains_registered_secret(value)
            && !redactor.contains_registered_secret(&value.to_ascii_lowercase())
    })
}

fn safe_recovery_host(host: &str, redactor: &Redactor) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
        })
        && !host.starts_with(['-', '.'])
        && !host.ends_with(['-', '.'])
        && !host.contains("..")
        && redactor.redact(host) == host
}

impl<T: SyncTransport> AsyncPollEngine<T> {
    pub fn new(
        pack: Arc<Pack>,
        model: &str,
        transport: T,
        max_artifact_bytes: u64,
    ) -> Result<Self, ContractError> {
        if pack.archetype().engine_id() != ENGINE_ID
            || pack.poll().is_none()
            || pack.model(model).is_none()
            || max_artifact_bytes == 0
            || max_artifact_bytes > usize::MAX as u64
        {
            return Err(ContractError::Provider {
                code: "config_invalid".into(),
            });
        }
        Ok(Self {
            pack,
            model: model.to_owned(),
            transport,
            max_artifact_bytes: max_artifact_bytes as usize,
            #[cfg(test)]
            poll_interval: None,
        })
    }

    /// Poll faster than the pack declares, so tests of real packs stay quick.
    #[cfg(test)]
    pub(crate) fn with_poll_interval_for_tests(mut self, interval: Duration) -> Self {
        self.poll_interval = Some(interval);
        self
    }

    fn poll_spec(&self) -> &PollSpec {
        self.pack.poll().expect("validated async pack")
    }

    fn auth(&self, secret: &ProviderSecret) -> Option<(String, String)> {
        let transport = self.pack.transport();
        let secret = std::str::from_utf8(secret.expose()).ok()?;
        Some((
            transport.auth_header.clone(),
            transport.auth_scheme.header_value(secret),
        ))
    }

    fn state_of(&self, body: &Value) -> Option<JobState> {
        select_path(body, &self.poll_spec().status)
            .first()
            .and_then(|value| value.as_str())
            .map(|status| self.poll_spec().classify(status))
    }

    /// Submit the job, with any input images loaded from `inputs` before
    /// anything is transmitted.
    fn submit_inner(
        &self,
        request: &NormalizedRequest,
        input: &Value,
        inputs: &dyn InputImageSource,
        secret: &ProviderSecret,
        vendor_idempotency_key: Option<&str>,
        observer: &dyn ProviderTransportObserver,
    ) -> Result<AdapterSubmission, ProviderFailure> {
        let none = Evidence::default();
        let pre_send = |code: &str| release(code, ProviderPhase::PreSend, &none);
        if vendor_idempotency_key.is_some() {
            return Err(pre_send("retry_not_supported"));
        }
        self.preflight_input(request, input)
            .map_err(|_| pre_send("invalid_request"))?;
        let prepared = self
            .pack
            .prepare_with_images(&self.model, input, inputs)
            .map_err(|error| match error {
                ContractError::Provider { code } if code == INPUT_ARTIFACT_UNAVAILABLE => {
                    pre_send(INPUT_ARTIFACT_UNAVAILABLE)
                }
                _ => pre_send("invalid_request"),
            })?;
        let (auth_name, auth_value) = self
            .auth(secret)
            .ok_or_else(|| pre_send("credential_invalid"))?;
        if !observer.allow_submission() {
            return Err(pre_send("provider_transport_evidence_unavailable"));
        }
        let deadline = InvocationDeadline::from_timeout(Duration::from_millis(
            self.pack.transport().timeout_ms,
        ))
        .map_err(|_| pre_send("config_invalid"))?;
        let timeout = deadline
            .remaining()
            .map_err(|_| pre_send("provider_pre_send_failure"))?;
        let response = self
            .transport
            .post_json(
                &self.pack.request_url(),
                (&auth_name, &auth_value),
                &self.pack.transport().headers,
                &prepared.body,
                timeout,
            )
            .map_err(|failure| match failure {
                TransportFailure::BeforeSend => pre_send("provider_pre_send_failure"),
                TransportFailure::UnknownOutcome { request_id } => reconcile(
                    "timeout_unknown_outcome",
                    ProviderPhase::Submission,
                    &Evidence {
                        request_id: secret_free_id(request_id, secret),
                        operation_id: None,
                    },
                ),
            })?;
        let TransportResponse {
            status,
            headers,
            body,
        } = response;
        let response = ProviderResponse { headers, body };
        let mut evidence = Evidence {
            request_id: secret_free_id(self.pack.provider_request_id(&response), secret),
            operation_id: None,
        };
        match status {
            200..=299 => {}
            400..=499 => {
                let mut failure =
                    release(rejection_code(status), ProviderPhase::Submission, &evidence);
                if self.pack.provider() == "flux" {
                    failure.evidence.request_id = failure
                        .evidence
                        .request_id
                        .filter(|id| safe_request_id(id, &prepared.body));
                    failure.submission_diagnostic = Some(Box::new(
                        SubmissionRejection::from_response(status, &response.body),
                    ));
                }
                return Err(failure);
            }
            _ => {
                return Err(reconcile(
                    "provider_failure",
                    ProviderPhase::Submission,
                    &evidence,
                ))
            }
        }
        // From here the provider has accepted the job.
        let operation_id = select_path(&response.body, &self.poll_spec().job_id)
            .first()
            .and_then(|value| match value {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            });
        let clean_operation_id = secret_free_id(operation_id.clone(), secret);
        if operation_id.is_some() && clean_operation_id.is_none() {
            return Err(reconcile(
                "malformed_response",
                ProviderPhase::Processing,
                &evidence,
            ));
        }
        evidence.operation_id = clean_operation_id.filter(|id| safe_job_id(id));
        match self.state_of(&response.body) {
            Some(JobState::Ready) => {
                return self
                    .complete(request, &response, &evidence, deadline, observer, secret)
                    .map(AdapterSubmission::Complete)
            }
            Some(JobState::Rejected(code)) => {
                return Err(release(&code, ProviderPhase::Processing, &evidence))
            }
            Some(JobState::Ambiguous(code)) => {
                return Err(reconcile(&code, ProviderPhase::Processing, &evidence))
            }
            Some(JobState::Unknown) => {
                return Err(reconcile(
                    "malformed_response",
                    ProviderPhase::Processing,
                    &evidence,
                ))
            }
            // A submission response without a status is pending once it names a job.
            Some(JobState::Pending) | None => {}
        }
        let job_id = evidence
            .operation_id
            .clone()
            .ok_or_else(|| reconcile("malformed_response", ProviderPhase::Processing, &evidence))?;
        let operation = self.checkpoint(&response.body, &evidence, job_id, deadline, secret)?;
        Ok(AdapterSubmission::Pending(operation))
    }

    /// Choose the polling host and record sanitized evidence about any URL the
    /// provider returned. A rejected origin remains checkpointable, but never
    /// falls back to a different host. Polling revalidates the same recorded
    /// origin against the pack before rebuilding a URL or making any request.
    fn checkpoint(
        &self,
        body: &Value,
        evidence: &Evidence,
        job_id: String,
        deadline: InvocationDeadline,
        secret: &ProviderSecret,
    ) -> Result<AsyncProviderOperation, ProviderFailure> {
        let poll = self.poll_spec();
        let endpoint_host = self
            .pack
            .request_url()
            .host_str()
            .expect("validated endpoint host")
            .to_owned();
        let returned = poll.url.as_deref().map(|path| {
            select_path(body, path)
                .first()
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        });
        let (polling_host, recovery) = match returned {
            None => (endpoint_host, None),
            Some(raw) => {
                let fingerprint = format!(
                    "sha256:{:x}",
                    Sha256::digest(
                        raw.as_deref()
                            .unwrap_or("polling-url-unavailable")
                            .as_bytes()
                    )
                );
                let mut reason = match raw.as_deref() {
                    None => Some("polling_url_unavailable"),
                    Some(raw) if raw.len() > MAX_POLLING_URL_BYTES => Some("url_too_long"),
                    Some(raw) if !raw.is_ascii() => Some("non_ascii_url"),
                    _ => None,
                };
                let parsed = raw
                    .as_deref()
                    .filter(|_| reason.is_none())
                    .and_then(|raw| Url::parse(raw).ok());
                if raw.is_some() && reason.is_none() && parsed.is_none() {
                    reason = Some("malformed_url");
                }
                // Host canonicalization folds case. Omit both literal and
                // ASCII-folded credential renderings from durable evidence.
                let folded_secret = secret
                    .expose()
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .collect::<Vec<_>>();
                let redactor = Redactor::new([secret.expose(), folded_secret.as_slice()]);
                let host = parsed
                    .as_ref()
                    .and_then(Url::host_str)
                    .filter(|host| safe_recovery_host(host, &redactor))
                    .map(str::to_owned);
                // Compare shape before allowlisting the host. Otherwise a URL
                // with both a foreign host and a bad path could be mistaken for
                // an origin that becomes safe after a host-policy update.
                let declared = self
                    .pack
                    .poll_url(&endpoint_host, &job_id)
                    .expect("validated declared poll URL");
                let mut explicit_port = None;
                if let (Some(raw), Some(url)) = (raw.as_deref(), parsed.as_ref()) {
                    let authority = raw
                        .split_once("://")
                        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
                        .unwrap_or("");
                    let raw_port = authority
                        .rsplit_once(':')
                        .and_then(|(_, port)| port.parse::<u16>().ok());
                    let has_explicit_port = authority.rsplit('@').next().is_some_and(|host| {
                        if host.starts_with('[') {
                            host.split_once(']')
                                .is_some_and(|(_, suffix)| suffix.starts_with(':'))
                        } else {
                            host.contains(':')
                        }
                    });
                    explicit_port = raw_port.filter(|port| {
                        let value = port.to_string();
                        redactor.redact(&value) == value
                    });
                    reason = reason.or_else(|| {
                        if authority.contains('%') {
                            Some("encoded_host")
                        } else if url.scheme() != "https" {
                            Some("scheme_not_https")
                        } else if !url.username().is_empty() || url.password().is_some() {
                            Some("userinfo_present")
                        } else if has_explicit_port || url.port().is_some() {
                            Some("explicit_port_present")
                        } else if url.fragment().is_some() {
                            Some("fragment_present")
                        } else if url.path() != declared.path() {
                            Some("path_contract_mismatch")
                        } else if url.query() != declared.query() {
                            Some("query_contract_mismatch")
                        } else if host.is_none() {
                            Some("polling_host_unavailable")
                        } else if self.pack.poll_url(url.host_str()?, &job_id).is_none() {
                            Some("host_not_allowlisted")
                        } else {
                            None
                        }
                    });
                }
                let context = PollingRecoveryContext {
                    schema_version: 1,
                    policy_version: POLLING_POLICY_VERSION.to_owned(),
                    scheme: parsed.as_ref().map(|url| {
                        if url.scheme() == "https" {
                            "https".to_owned()
                        } else {
                            "other".to_owned()
                        }
                    }),
                    normalized_host: host.clone(),
                    explicit_port,
                    endpoint_shape: match parsed.as_ref() {
                        Some(url) if url.path() == declared.path() => "declared",
                        Some(_) => "unexpected",
                        None => "unparseable",
                    }
                    .to_owned(),
                    query_keys: parsed
                        .as_ref()
                        .into_iter()
                        .flat_map(Url::query_pairs)
                        .filter_map(|(key, _)| {
                            (!key.is_empty()
                                && key.len() <= 64
                                && key.bytes().all(|byte| {
                                    byte.is_ascii_lowercase()
                                        || byte.is_ascii_digit()
                                        || matches!(byte, b'-' | b'_' | b'.')
                                })
                                && redactor.redact(&key) == key)
                                .then(|| key.into_owned())
                        })
                        .take(8)
                        .collect(),
                    url_fingerprint: fingerprint,
                    validation_reason: reason.map(str::to_owned),
                };
                (
                    host.unwrap_or_else(|| "unavailable".to_owned()),
                    Some(context),
                )
            }
        };
        let operation = AsyncProviderOperation {
            provider_request_id: evidence.request_id.clone().filter(|id| safe_job_id(id)),
            provider_operation_id: job_id,
            polling_host,
            polling_recovery: recovery,
            deadline_unix_ms: deadline.unix_millis(),
        };
        operation.validate().map_err(|_| {
            reconcile(
                "invalid_provider_operation",
                ProviderPhase::Processing,
                evidence,
            )
        })?;
        Ok(operation)
    }

    fn poll_inner(
        &self,
        request: &NormalizedRequest,
        input: &Value,
        secret: &ProviderSecret,
        operation: &AsyncProviderOperation,
        observer: &dyn ProviderTransportObserver,
    ) -> Result<AdapterOutcome, ProviderFailure> {
        let mut evidence = Evidence {
            request_id: secret_free_id(operation.provider_request_id.clone(), secret),
            operation_id: secret_free_id(Some(operation.provider_operation_id.clone()), secret),
        };
        let processing =
            |code: &str, evidence: &Evidence| reconcile(code, ProviderPhase::Processing, evidence);
        if evidence.request_id != operation.provider_request_id
            || evidence.operation_id.as_deref() != Some(operation.provider_operation_id.as_str())
        {
            return Err(processing("invalid_provider_operation", &evidence));
        }
        self.preflight_input(request, input)
            .map_err(|_| processing("invalid_request", &evidence))?;
        operation
            .validate()
            .map_err(|_| processing("invalid_provider_operation", &evidence))?;
        if operation.polling_recovery.as_ref().is_some_and(|context| {
            context.scheme.as_deref() != Some("https")
                || context.explicit_port.is_some()
                || context.endpoint_shape != "declared"
                || context.normalized_host.as_deref() != Some(operation.polling_host.as_str())
                || !context.query_keys.iter().map(String::as_str).eq(self
                    .poll_spec()
                    .query
                    .keys()
                    .take(8)
                    .map(String::as_str))
                || context
                    .validation_reason
                    .as_deref()
                    .is_some_and(|reason| reason != "host_not_allowlisted")
        }) {
            return Err(processing("polling_origin_rejected", &evidence));
        }
        let deadline = InvocationDeadline::from_unix_millis(operation.deadline_unix_ms)
            .map_err(|_| processing("timeout_unknown_outcome", &evidence))?;
        let poll_url = self
            .pack
            .poll_url(&operation.polling_host, &operation.provider_operation_id)
            .ok_or_else(|| processing("polling_origin_rejected", &evidence))?;
        let (auth_name, auth_value) = self
            .auth(secret)
            .ok_or_else(|| processing("credential_invalid", &evidence))?;
        let interval = Duration::from_millis(self.poll_spec().interval_ms);
        #[cfg(test)]
        let interval = self.poll_interval.unwrap_or(interval);
        loop {
            let remaining = deadline
                .remaining()
                .map_err(|_| processing("timeout_unknown_outcome", &evidence))?;
            thread::sleep(interval.min(remaining));
            if !observer.record(ProviderTransportInteraction::Poll) {
                return Err(processing(
                    "provider_transport_evidence_unavailable",
                    &evidence,
                ));
            }
            let timeout = deadline
                .remaining()
                .map_err(|_| processing("timeout_unknown_outcome", &evidence))?;
            let TransportResponse {
                status,
                headers,
                body,
            } = self
                .transport
                .get_json(
                    &poll_url,
                    (&auth_name, &auth_value),
                    &self.pack.transport().headers,
                    timeout,
                )
                .map_err(|failure| {
                    let request_id = match failure {
                        TransportFailure::UnknownOutcome { request_id } => request_id,
                        TransportFailure::BeforeSend => None,
                    };
                    processing(
                        "timeout_unknown_outcome",
                        &Evidence {
                            request_id: evidence
                                .request_id
                                .clone()
                                .or_else(|| secret_free_id(request_id, secret)),
                            operation_id: evidence.operation_id.clone(),
                        },
                    )
                })?;
            let response = ProviderResponse { headers, body };
            if evidence.request_id.is_none() {
                evidence.request_id =
                    secret_free_id(self.pack.provider_request_id(&response), secret);
            }
            // The job was accepted, so even a 4xx on a poll is not proof of no charge.
            if !(200..300).contains(&status) {
                let code = if (400..500).contains(&status) {
                    rejection_code(status)
                } else {
                    "provider_failure"
                };
                return Err(processing(code, &evidence));
            }
            let returned_job = select_path(&response.body, &self.poll_spec().job_id)
                .first()
                .map(|value| match value {
                    Value::String(text) => text.trim().to_owned(),
                    other => other.to_string(),
                });
            if returned_job.is_some_and(|id| id != operation.provider_operation_id) {
                return Err(processing(
                    "provider_operation_identity_mismatch",
                    &evidence,
                ));
            }
            match self.state_of(&response.body) {
                Some(JobState::Pending) => continue,
                Some(JobState::Ready) => {
                    return self.complete(request, &response, &evidence, deadline, observer, secret)
                }
                Some(JobState::Rejected(code)) => {
                    return Err(release(&code, ProviderPhase::Processing, &evidence))
                }
                Some(JobState::Ambiguous(code)) => return Err(processing(&code, &evidence)),
                Some(JobState::Unknown) | None => {
                    return Err(processing("malformed_response", &evidence))
                }
            }
        }
    }

    fn complete(
        &self,
        request: &NormalizedRequest,
        response: &ProviderResponse,
        evidence: &Evidence,
        deadline: InvocationDeadline,
        observer: &dyn ProviderTransportObserver,
        secret: &ProviderSecret,
    ) -> Result<AdapterOutcome, ProviderFailure> {
        let downloads = EngineDownloads {
            transport: &self.transport,
            max_bytes: self.max_artifact_bytes as u64,
            deadline,
            observer: Some(observer),
        };
        // Mapping may fall back to the response's own ID when the submission
        // had none. Filter both result paths so that fallback cannot reintroduce
        // a credential-bearing value into success or reconciliation evidence.
        match self.pack.map_response(
            request,
            response,
            evidence,
            &downloads,
            self.max_artifact_bytes,
        ) {
            Ok(mut outcome) => {
                outcome.provider_request_id = secret_free_id(outcome.provider_request_id, secret);
                outcome.provider_operation_id =
                    secret_free_id(outcome.provider_operation_id, secret);
                if outcome.provider_request_id.is_none() && outcome.provider_operation_id.is_none()
                {
                    return Err(reconcile(
                        "pack_response_request_id_missing",
                        ProviderPhase::Processing,
                        evidence,
                    ));
                }
                Ok(outcome)
            }
            Err(mut failure) => {
                failure.evidence.request_id = secret_free_id(failure.evidence.request_id, secret);
                failure.evidence.operation_id =
                    secret_free_id(failure.evidence.operation_id, secret);
                Err(failure)
            }
        }
    }
}

impl<T: SyncTransport> ProviderAdapter for AsyncPollEngine<T> {
    fn adapter_id(&self) -> &str {
        self.pack.adapter_id()
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            vendor_enforced_idempotency: false,
        }
    }

    fn validate_request(&self, request: &NormalizedRequest) -> Result<(), ContractError> {
        request.validate()?;
        if request.provider != self.pack.provider() || request.model != self.model {
            return Err(ContractError::Provider {
                code: "invalid_request".into(),
            });
        }
        Ok(())
    }

    fn preflight_input(
        &self,
        request: &NormalizedRequest,
        normalized_input: &Value,
    ) -> Result<(), ContractError> {
        self.validate_request(request)?;
        if self.pack.prepare(&self.model, normalized_input)?.request != *request {
            return Err(ContractError::IndeterminableCost);
        }
        Ok(())
    }

    /// Submit and, when the job is still running, keep polling in-process.
    fn invoke(
        &self,
        request: &NormalizedRequest,
        normalized_input: &Value,
        secret: &ProviderSecret,
        vendor_idempotency_key: Option<&str>,
    ) -> Result<AdapterOutcome, ProviderFailure> {
        self.invoke_observed(
            request,
            normalized_input,
            secret,
            vendor_idempotency_key,
            &NoopProviderTransportObserver,
        )
    }

    fn invoke_observed(
        &self,
        request: &NormalizedRequest,
        normalized_input: &Value,
        secret: &ProviderSecret,
        vendor_idempotency_key: Option<&str>,
        observer: &dyn ProviderTransportObserver,
    ) -> Result<AdapterOutcome, ProviderFailure> {
        match self.submit_inner(
            request,
            normalized_input,
            &NoInputImages,
            secret,
            vendor_idempotency_key,
            observer,
        )? {
            AdapterSubmission::Complete(outcome) => Ok(outcome),
            AdapterSubmission::Pending(operation) => {
                self.poll_inner(request, normalized_input, secret, &operation, observer)
            }
        }
    }

    fn submit(
        &self,
        request: &NormalizedRequest,
        normalized_input: &Value,
        secret: &ProviderSecret,
        vendor_idempotency_key: Option<&str>,
    ) -> Result<AdapterSubmission, ProviderFailure> {
        self.submit_inner(
            request,
            normalized_input,
            &NoInputImages,
            secret,
            vendor_idempotency_key,
            &NoopProviderTransportObserver,
        )
    }

    fn submit_observed(
        &self,
        request: &NormalizedRequest,
        normalized_input: &Value,
        secret: &ProviderSecret,
        vendor_idempotency_key: Option<&str>,
        observer: &dyn ProviderTransportObserver,
    ) -> Result<AdapterSubmission, ProviderFailure> {
        self.submit_inner(
            request,
            normalized_input,
            &NoInputImages,
            secret,
            vendor_idempotency_key,
            observer,
        )
    }

    fn submit_with_inputs(
        &self,
        request: &NormalizedRequest,
        normalized_input: &Value,
        inputs: &dyn InputImageSource,
        secret: &ProviderSecret,
        vendor_idempotency_key: Option<&str>,
        observer: &dyn ProviderTransportObserver,
    ) -> Result<AdapterSubmission, ProviderFailure> {
        self.submit_inner(
            request,
            normalized_input,
            inputs,
            secret,
            vendor_idempotency_key,
            observer,
        )
    }

    fn poll(
        &self,
        request: &NormalizedRequest,
        normalized_input: &Value,
        secret: &ProviderSecret,
        operation: &AsyncProviderOperation,
    ) -> Result<AdapterOutcome, ProviderFailure> {
        self.poll_inner(
            request,
            normalized_input,
            secret,
            operation,
            &NoopProviderTransportObserver,
        )
    }

    fn poll_observed(
        &self,
        request: &NormalizedRequest,
        normalized_input: &Value,
        secret: &ProviderSecret,
        operation: &AsyncProviderOperation,
        observer: &dyn ProviderTransportObserver,
    ) -> Result<AdapterOutcome, ProviderFailure> {
        self.poll_inner(request, normalized_input, secret, operation, observer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        provider::{
            conformance::{assert_adapter_conformance, Case, Observation},
            contract::{ActualVendorCost, PricingCatalog, SpendDisposition},
            http_kernel::ArtifactDownloadPolicy,
            pack::ArtifactFetchError,
        },
        secrets::secret_for_test,
    };
    use serde_json::json;
    use std::{
        collections::{BTreeMap, VecDeque},
        sync::Mutex,
    };

    const PACK: &str = include_str!("../../../../fixtures/packs/async-image.toml");
    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4,
        0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5,
        1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    const MAX_ARTIFACT: u64 = 1024;

    #[derive(Clone)]
    struct Fake {
        submit: Result<TransportResponse, TransportFailure>,
        polls: Arc<Mutex<VecDeque<Result<TransportResponse, TransportFailure>>>>,
        posts: Arc<Mutex<u32>>,
        poll_urls: Arc<Mutex<Vec<String>>>,
        artifact_urls: Arc<Mutex<Vec<String>>>,
        artifact: Vec<u8>,
    }

    fn ok(body: Value) -> Result<TransportResponse, TransportFailure> {
        status(200, body)
    }
    fn status(code: u16, body: Value) -> Result<TransportResponse, TransportFailure> {
        Ok(TransportResponse {
            status: code,
            headers: BTreeMap::from([("x-request-id".into(), "req-1".into())]),
            body,
        })
    }
    fn accepted() -> Value {
        json!({"id": "job-1", "polling_url": "https://api.eu.async-image.test/v1/get_result?id=job-1"})
    }
    fn ready() -> Value {
        json!({"id": "job-1", "status": "Ready", "cost": 3.5,
               "result": {"sample": "https://delivery.eu1.async-image.test/out.png"}})
    }

    impl Fake {
        fn new(submit: Value, polls: Vec<Value>) -> Self {
            Self {
                submit: ok(submit),
                polls: Arc::new(Mutex::new(polls.into_iter().map(ok).collect())),
                posts: Arc::default(),
                poll_urls: Arc::default(),
                artifact_urls: Arc::default(),
                artifact: PNG.to_vec(),
            }
        }
    }

    impl SyncTransport for Fake {
        fn post_json(
            &self,
            _: &Url,
            auth: (&str, &str),
            _: &BTreeMap<String, String>,
            _: &Value,
            _: Duration,
        ) -> Result<TransportResponse, TransportFailure> {
            assert_eq!(auth.0, "x-key");
            *self.posts.lock().unwrap() += 1;
            self.submit.clone()
        }
        fn get_json(
            &self,
            url: &Url,
            _: (&str, &str),
            _: &BTreeMap<String, String>,
            _: Duration,
        ) -> Result<TransportResponse, TransportFailure> {
            self.poll_urls.lock().unwrap().push(url.to_string());
            self.polls
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(TransportFailure::UnknownOutcome { request_id: None }))
        }
        fn download(
            &self,
            url: &Url,
            policy: &ArtifactDownloadPolicy,
            _: InvocationDeadline,
        ) -> Result<Vec<u8>, ArtifactFetchError> {
            self.artifact_urls.lock().unwrap().push(url.to_string());
            policy
                .validate_url(url)
                .map_err(|_| ArtifactFetchError::Failed)?;
            if self.artifact.len() > policy.max_bytes() {
                return Err(ArtifactFetchError::TooLarge);
            }
            Ok(self.artifact.clone())
        }
    }

    fn engine(transport: Fake) -> AsyncPollEngine<Fake> {
        AsyncPollEngine::new(
            Arc::new(Pack::from_toml_str(PACK).unwrap()),
            "image-v1",
            transport,
            MAX_ARTIFACT,
        )
        .unwrap()
    }
    fn input() -> Value {
        json!({"prompt": "a lighthouse"})
    }
    fn request() -> NormalizedRequest {
        Pack::from_toml_str(PACK)
            .unwrap()
            .prepare("image-v1", &input())
            .unwrap()
            .request
    }

    const ID_SECRET: &str = "SeCrEt-CaNaRy";

    fn credential_bearing_ids() -> Vec<String> {
        [ID_SECRET, "secret-canary", "SECRET-CANARY"]
            .into_iter()
            .flat_map(|value| [value.to_owned(), format!("provider-{value}-123")])
            .collect()
    }

    fn assert_no_credential_metadata(value: &impl serde::Serialize) {
        let serialized = serde_json::to_string(value).unwrap().to_ascii_lowercase();
        assert!(!serialized.contains("secret-canary"), "{serialized}");
    }

    #[test]
    fn submission_and_immediate_results_omit_credential_bearing_request_ids() {
        for request_id in credential_bearing_ids() {
            for body_id in [false, true] {
                let source = if body_id {
                    PACK.replace(
                        "request_id_headers = [\"x-request-id\"]",
                        "provider_request_id = \"/request_id\"",
                    )
                } else {
                    PACK.to_owned()
                };
                for scenario in [
                    "pending",
                    "ready",
                    "mapping_error",
                    "rejected",
                    "ambiguous",
                    "4xx",
                    "5xx",
                ] {
                    let mut body = if matches!(scenario, "ready" | "mapping_error") {
                        ready()
                    } else {
                        accepted()
                    };
                    body["request_id"] = json!(request_id);
                    match scenario {
                        "mapping_error" => body["cost"] = json!("unreadable"),
                        "rejected" => body["status"] = json!("Content Moderated"),
                        "ambiguous" => body["status"] = json!("Task not found"),
                        _ => {}
                    }
                    let mut fake = Fake::new(body, vec![ready()]);
                    let response = fake.submit.as_mut().unwrap();
                    response
                        .headers
                        .insert("x-request-id".into(), request_id.clone());
                    response.status = match scenario {
                        "4xx" => 400,
                        "5xx" => 502,
                        _ => 200,
                    };
                    let result = AsyncPollEngine::new(
                        Arc::new(Pack::from_toml_str(&source).unwrap()),
                        "image-v1",
                        fake.clone(),
                        MAX_ARTIFACT,
                    )
                    .unwrap()
                    .submit(
                        &request(),
                        &input(),
                        &secret_for_test(ID_SECRET),
                        None,
                    );
                    assert_no_credential_metadata(&result);
                    match result {
                        Ok(AdapterSubmission::Pending(operation)) => {
                            assert_eq!(scenario, "pending");
                            assert_eq!(operation.provider_request_id, None);
                            assert_eq!(operation.provider_operation_id, "job-1");
                        }
                        Ok(AdapterSubmission::Complete(outcome)) => {
                            assert!(matches!(scenario, "ready" | "mapping_error"));
                            assert_eq!(
                                outcome.billing_failure.as_deref(),
                                (scenario == "mapping_error")
                                    .then_some("pack_response_cost_invalid")
                            );
                            assert_eq!(outcome.provider_request_id, None);
                            assert_eq!(outcome.provider_operation_id.as_deref(), Some("job-1"));
                            outcome.validate().unwrap();
                        }
                        Err(failure) => {
                            assert!(!matches!(scenario, "pending" | "ready"));
                            assert_eq!(failure.evidence.request_id, None);
                        }
                    }
                    assert_eq!(*fake.posts.lock().unwrap(), 1);
                    assert!(fake.poll_urls.lock().unwrap().is_empty());
                }
            }
        }
    }

    #[test]
    fn credential_bearing_job_ids_reconcile_without_checkpoint_or_polling() {
        for job_id in credential_bearing_ids() {
            for immediately_ready in [false, true] {
                let mut body = if immediately_ready {
                    ready()
                } else {
                    accepted()
                };
                body["id"] = json!(job_id);
                let fake = Fake::new(body, vec![ready()]);
                let failure = engine(fake.clone())
                    .submit(&request(), &input(), &secret_for_test(ID_SECRET), None)
                    .unwrap_err();
                assert_eq!(failure.spend_disposition, SpendDisposition::Reconcile);
                assert_eq!(failure.evidence.request_id.as_deref(), Some("req-1"));
                assert_eq!(failure.evidence.operation_id, None);
                assert_no_credential_metadata(&failure);
                assert_eq!(*fake.posts.lock().unwrap(), 1);
                assert!(fake.poll_urls.lock().unwrap().is_empty());
                assert!(fake.artifact_urls.lock().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn transport_failures_and_new_poll_ids_cannot_expose_credentials() {
        for request_id in credential_bearing_ids() {
            let fake = Fake {
                submit: Err(TransportFailure::UnknownOutcome {
                    request_id: Some(request_id.clone()),
                }),
                ..Fake::new(Value::Null, vec![])
            };
            let failure = engine(fake.clone())
                .submit(&request(), &input(), &secret_for_test(ID_SECRET), None)
                .unwrap_err();
            assert_eq!(failure.evidence.request_id, None);
            assert_no_credential_metadata(&failure);
            assert!(fake.poll_urls.lock().unwrap().is_empty());

            let mut initial = Fake::new(accepted(), vec![]);
            initial.submit.as_mut().unwrap().headers.clear();
            let AdapterSubmission::Pending(operation) = engine(initial)
                .submit(&request(), &input(), &secret_for_test(ID_SECRET), None)
                .unwrap()
            else {
                panic!("expected checkpoint")
            };
            assert_eq!(operation.provider_request_id, None);
            for mapping_error in [false, true] {
                let mut body = ready();
                if mapping_error {
                    body["cost"] = json!("unreadable");
                }
                let resumed = Fake::new(Value::Null, vec![body]);
                resumed.polls.lock().unwrap()[0]
                    .as_mut()
                    .unwrap()
                    .headers
                    .insert("x-request-id".into(), request_id.clone());
                let result = engine(resumed.clone()).poll(
                    &request(),
                    &input(),
                    &secret_for_test(ID_SECRET),
                    &operation,
                );
                assert_no_credential_metadata(&result);
                let outcome = result.unwrap();
                assert_eq!(
                    outcome.billing_failure.as_deref(),
                    mapping_error.then_some("pack_response_cost_invalid")
                );
                assert_eq!(outcome.provider_request_id, None);
                assert_eq!(outcome.provider_operation_id.as_deref(), Some("job-1"));
                outcome.validate().unwrap();
                assert_eq!(*resumed.posts.lock().unwrap(), 0);
                assert_eq!(resumed.poll_urls.lock().unwrap().len(), 1);
            }
            let resumed = Fake::new(Value::Null, vec![]);
            resumed
                .polls
                .lock()
                .unwrap()
                .push_back(Err(TransportFailure::UnknownOutcome {
                    request_id: Some(request_id),
                }));
            let failure = engine(resumed.clone())
                .poll(
                    &request(),
                    &input(),
                    &secret_for_test(ID_SECRET),
                    &operation,
                )
                .unwrap_err();
            assert_eq!(failure.evidence.request_id, None);
            assert_eq!(failure.evidence.operation_id.as_deref(), Some("job-1"));
            assert_no_credential_metadata(&failure);
            assert_eq!(resumed.poll_urls.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn tainted_checkpoint_ids_are_rejected_before_restart_traffic() {
        struct NoTraffic;
        impl ProviderTransportObserver for NoTraffic {
            fn record(&self, _: ProviderTransportInteraction) -> bool {
                panic!("tainted checkpoint must fail before any transport boundary")
            }
        }
        let first = Fake::new(accepted(), vec![]);
        let AdapterSubmission::Pending(checkpoint) = engine(first)
            .submit(&request(), &input(), &secret_for_test(ID_SECRET), None)
            .unwrap()
        else {
            panic!("expected checkpoint")
        };
        for id in credential_bearing_ids() {
            for taint_job in [false, true] {
                let mut operation = checkpoint.clone();
                if taint_job {
                    operation.provider_operation_id = id.clone();
                } else {
                    operation.provider_request_id = Some(id.clone());
                }
                let stored =
                    serde_json::from_str(&serde_json::to_string(&operation).unwrap()).unwrap();
                let resumed = Fake::new(Value::Null, vec![ready()]);
                let failure = engine(resumed.clone())
                    .poll_observed(
                        &request(),
                        &input(),
                        &secret_for_test(ID_SECRET),
                        &stored,
                        &NoTraffic,
                    )
                    .unwrap_err();
                assert_eq!(failure.code, "invalid_provider_operation");
                assert_eq!(failure.spend_disposition, SpendDisposition::Reconcile);
                assert_no_credential_metadata(&failure);
                assert_eq!(
                    failure.evidence.request_id.as_deref(),
                    if taint_job { Some("req-1") } else { None }
                );
                assert_eq!(
                    failure.evidence.operation_id.as_deref(),
                    if taint_job { None } else { Some("job-1") }
                );
                assert_eq!(*resumed.posts.lock().unwrap(), 0);
                assert!(resumed.poll_urls.lock().unwrap().is_empty());
                assert!(resumed.artifact_urls.lock().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn encoded_credentials_are_omitted_without_restricting_clean_http_request_ids() {
        let fake = Fake {
            submit: Err(TransportFailure::UnknownOutcome {
                request_id: Some("provider-Key%2FValue-123".into()),
            }),
            ..Fake::new(Value::Null, vec![])
        };
        let failure = engine(fake)
            .submit(&request(), &input(), &secret_for_test("Key/Value"), None)
            .unwrap_err();
        assert_eq!(failure.evidence.request_id, None);

        let mut fake = Fake::new(ready(), vec![]);
        fake.submit
            .as_mut()
            .unwrap()
            .headers
            .insert("x-request-id".into(), "opaque/request+header".into());
        let AdapterSubmission::Complete(outcome) = engine(fake)
            .submit(&request(), &input(), &secret_for_test(ID_SECRET), None)
            .unwrap()
        else {
            panic!("expected completed job");
        };
        assert_eq!(
            outcome.provider_request_id.as_deref(),
            Some("opaque/request+header")
        );
        outcome.validate().unwrap();
    }

    #[test]
    fn fixture_async_pack_passes_executor_conformance() {
        assert_adapter_conformance(|case| {
            let mut fake = match case {
                Case::Rejection => Fake {
                    submit: status(400, Value::Null),
                    ..Fake::new(Value::Null, vec![])
                },
                Case::AmbiguousPostSend => Fake {
                    submit: Err(TransportFailure::UnknownOutcome { request_id: None }),
                    ..Fake::new(Value::Null, vec![])
                },
                Case::HostPolicy => {
                    let mut foreign = ready();
                    foreign["result"]["sample"] = json!("https://evil.example/out.png");
                    Fake::new(accepted(), vec![foreign])
                }
                _ => Fake::new(
                    accepted(),
                    vec![json!({"id": "job-1", "status": "Pending"}), ready()],
                ),
            };
            match case {
                Case::EvidenceRetention => fake.artifact = b"not an image".to_vec(),
                Case::ArtifactBound => fake.artifact = vec![0; MAX_ARTIFACT as usize + 1],
                _ => {}
            }
            let posts = fake.posts.clone();
            let engine = engine(fake);
            let mut request = request();
            if matches!(case, Case::InvalidRequest) {
                request.set_quantity("image_count", Some(2));
            }
            let result = engine.invoke(
                &request,
                &input(),
                &secret_for_test("secret-canary"),
                matches!(case, Case::UnsafeRetry).then_some("opaque-key"),
            );
            let submissions = *posts.lock().unwrap();
            Observation {
                result,
                submissions,
            }
        });
    }

    #[test]
    fn restart_during_polling_resumes_from_the_checkpoint_without_resubmitting() {
        let mut first = Fake::new(accepted(), vec![]);
        first.submit.as_mut().unwrap().headers =
            BTreeMap::from([("x-request-id".into(), "req-submit".into())]);
        let submission = engine(first.clone())
            .submit(&request(), &input(), &secret_for_test("k"), None)
            .unwrap();
        let AdapterSubmission::Pending(operation) = submission else {
            panic!("expected a pending job");
        };
        assert_eq!(*first.posts.lock().unwrap(), 1);
        assert_eq!(operation.provider_operation_id, "job-1");
        assert_eq!(operation.provider_request_id.as_deref(), Some("req-submit"));
        assert_eq!(operation.polling_host, "api.eu.async-image.test");
        assert_eq!(
            operation
                .polling_recovery
                .as_ref()
                .unwrap()
                .validation_reason,
            None
        );

        // The checkpoint round-trips through durable storage; a new process
        // with a new engine resumes polling only.
        let stored: AsyncProviderOperation =
            serde_json::from_str(&serde_json::to_string(&operation).unwrap()).unwrap();
        let resumed = Fake::new(
            Value::Null,
            vec![json!({"id": "job-1", "status": "Generating"}), ready()],
        );
        for (response, request_id) in resumed
            .polls
            .lock()
            .unwrap()
            .iter_mut()
            .zip(["req-pending-poll", "req-ready-poll"])
        {
            response.as_mut().unwrap().headers =
                BTreeMap::from([("x-request-id".into(), request_id.into())]);
        }
        let poll_urls = resumed.poll_urls.clone();
        let posts = resumed.posts.clone();
        let outcome = engine(resumed)
            .poll(&request(), &input(), &secret_for_test("k"), &stored)
            .unwrap();
        assert_eq!(*posts.lock().unwrap(), 0);
        assert_eq!(
            poll_urls.lock().unwrap().as_slice(),
            [
                "https://api.eu.async-image.test/v1/get_result?id=job-1",
                "https://api.eu.async-image.test/v1/get_result?id=job-1"
            ]
        );
        outcome.validate().unwrap();
        assert_eq!(outcome.provider_operation_id.as_deref(), Some("job-1"));
        assert_eq!(outcome.provider_request_id, stored.provider_request_id);
        assert_eq!(outcome.provider_request_id.as_deref(), Some("req-submit"));
        // 3.5 one-cent credits are exactly $0.035.
        assert_eq!(
            outcome.actual_vendor_cost,
            Some(ActualVendorCost::new(35, 3, "USD").unwrap())
        );
        let pack = Pack::from_toml_str(PACK).unwrap();
        let catalog = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2, "catalog_version": "v", "rules": pack.pricing_rules()
            }))
            .unwrap(),
        )
        .unwrap();
        let snapshot = catalog.snapshot(&request()).unwrap();
        // 0.5¢ per request + 3¢ per image, held and settled exactly.
        assert_eq!(snapshot.estimated_units, 35_000);
        let settled = snapshot
            .settle_precise(
                outcome.usage.as_ref().unwrap(),
                outcome.actual_vendor_cost.as_ref(),
                snapshot.estimated_units,
            )
            .unwrap();
        assert_eq!(settled.budget_units, 35_000);
    }

    #[test]
    fn a_ready_poll_supplies_a_request_id_when_submission_did_not_have_one() {
        let mut first = Fake::new(accepted(), vec![]);
        first.submit.as_mut().unwrap().headers.clear();
        let AdapterSubmission::Pending(operation) = engine(first.clone())
            .submit(&request(), &input(), &secret_for_test("k"), None)
            .unwrap()
        else {
            panic!("expected a pending job");
        };
        assert_eq!(operation.provider_request_id, None);
        let stored: AsyncProviderOperation =
            serde_json::from_str(&serde_json::to_string(&operation).unwrap()).unwrap();
        let resumed = Fake::new(Value::Null, vec![ready()]);
        resumed.polls.lock().unwrap()[0].as_mut().unwrap().headers =
            BTreeMap::from([("x-request-id".into(), "req-ready-poll".into())]);
        let outcome = engine(resumed.clone())
            .poll(&request(), &input(), &secret_for_test("k"), &stored)
            .unwrap();
        outcome.validate().unwrap();
        assert_eq!(
            outcome.provider_request_id.as_deref(),
            Some("req-ready-poll")
        );
        assert_eq!(outcome.provider_operation_id.as_deref(), Some("job-1"));
        assert_eq!(*first.posts.lock().unwrap(), 1);
        assert_eq!(*resumed.posts.lock().unwrap(), 0);
        assert_eq!(resumed.poll_urls.lock().unwrap().len(), 1);
    }

    #[test]
    fn rejected_returned_origins_are_checkpointed_and_never_polled_after_restart() {
        struct NoTraffic;
        impl ProviderTransportObserver for NoTraffic {
            fn record(&self, _: ProviderTransportInteraction) -> bool {
                panic!("rejected polling origins cannot reach a transport boundary")
            }
        }
        for (returned, reason, host) in [
            (None, "polling_url_unavailable", None),
            (Some(json!(7)), "polling_url_unavailable", None),
            (Some(json!("not a URL")), "malformed_url", None),
            (
                Some(json!(format!(
                    "https://api.eu.async-image.test/v1/get_result?id=job-1&padding={}",
                    "x".repeat(MAX_POLLING_URL_BYTES)
                ))),
                "url_too_long",
                None,
            ),
            (
                Some(json!("https://éxample.test/v1/get_result?id=job-1")),
                "non_ascii_url",
                None,
            ),
            (
                Some(json!("https://attacker.example/v1/get_result?id=job-1")),
                "host_not_allowlisted",
                Some("attacker.example"),
            ),
            (
                Some(json!("https://api.eu.async-image.test/v2/other?id=job-1")),
                "path_contract_mismatch",
                Some("api.eu.async-image.test"),
            ),
            (
                Some(json!("https://attacker.example/v2/other?id=job-1")),
                "path_contract_mismatch",
                Some("attacker.example"),
            ),
            (
                Some(json!(
                    "https://attacker.example/v1/get_result?id=another-job"
                )),
                "query_contract_mismatch",
                Some("attacker.example"),
            ),
            (
                Some(json!(
                    "http://api.eu.async-image.test/v1/get_result?id=job-1"
                )),
                "scheme_not_https",
                Some("api.eu.async-image.test"),
            ),
            (
                Some(json!(
                    "https://user@api.eu.async-image.test/v1/get_result?id=job-1"
                )),
                "userinfo_present",
                Some("api.eu.async-image.test"),
            ),
            (
                Some(json!(
                    "https://api.eu.async-image.test:443/v1/get_result?id=job-1"
                )),
                "explicit_port_present",
                Some("api.eu.async-image.test"),
            ),
            (
                Some(json!(
                    "https://api.eu.async-image.test/v1/get_result?id=job-1#fragment"
                )),
                "fragment_present",
                Some("api.eu.async-image.test"),
            ),
            (
                Some(json!(
                    "https://%61pi.eu.async-image.test/v1/get_result?id=job-1"
                )),
                "encoded_host",
                Some("api.eu.async-image.test"),
            ),
            (
                Some(json!(
                    "https://secret-canary.example/v1/get_result?id=job-1"
                )),
                "polling_host_unavailable",
                None,
            ),
        ] {
            let mut body = accepted();
            if let Some(returned) = returned {
                body["polling_url"] = returned;
            } else {
                body.as_object_mut().unwrap().remove("polling_url");
            }
            let first = Fake::new(body, vec![ready()]);
            let AdapterSubmission::Pending(operation) = engine(first.clone())
                .submit(
                    &request(),
                    &input(),
                    &secret_for_test("secret-canary"),
                    None,
                )
                .unwrap()
            else {
                panic!("accepted job identity must remain checkpointable");
            };
            operation.validate().unwrap();
            assert_eq!(*first.posts.lock().unwrap(), 1, "{reason}");
            assert!(first.poll_urls.lock().unwrap().is_empty(), "{reason}");
            assert_eq!(
                operation.polling_host,
                host.unwrap_or("unavailable"),
                "{reason}"
            );
            let recovery = operation.polling_recovery.as_ref().unwrap();
            assert_eq!(recovery.validation_reason.as_deref(), Some(reason));
            assert_eq!(recovery.normalized_host.as_deref(), host);
            let durable = serde_json::to_string(&operation).unwrap();
            assert!(!durable.contains("https://"));
            assert!(!durable.contains("secret-canary"));
            let stored: AsyncProviderOperation = serde_json::from_str(&durable).unwrap();
            assert_eq!(stored.deadline_unix_ms, operation.deadline_unix_ms);
            let resumed = Fake::new(Value::Null, vec![ready()]);
            let failure = engine(resumed.clone())
                .poll_observed(
                    &request(),
                    &input(),
                    &secret_for_test("secret-canary"),
                    &stored,
                    &NoTraffic,
                )
                .unwrap_err();
            assert_eq!(failure.code, "polling_origin_rejected", "{reason}");
            assert_eq!(failure.spend_disposition, SpendDisposition::Reconcile);
            assert_eq!(failure.evidence.operation_id.as_deref(), Some("job-1"));
            assert_eq!(*resumed.posts.lock().unwrap(), 0, "{reason}");
            assert!(resumed.poll_urls.lock().unwrap().is_empty(), "{reason}");
            assert!(resumed.artifact_urls.lock().unwrap().is_empty(), "{reason}");
        }
    }

    #[test]
    fn a_pack_without_a_returned_url_contract_polls_the_declared_endpoint() {
        let source = PACK
            .lines()
            .filter(|line| !line.starts_with("url = ") && !line.starts_with("hosts = "))
            .collect::<Vec<_>>()
            .join("\n");
        // Artifact downloads still need their own host allowlist.
        let source = source.replace(
            "[artifacts]",
            "[artifacts]\nhosts = [\"delivery.*.async-image.test\"]",
        );
        let pack = Arc::new(Pack::from_toml_str(&source).unwrap());
        let request = pack.prepare("image-v1", &input()).unwrap().request;
        let fake = Fake::new(accepted(), vec![ready()]);
        let engine = AsyncPollEngine::new(pack, "image-v1", fake.clone(), MAX_ARTIFACT).unwrap();
        let outcome = engine
            .invoke(&request, &input(), &secret_for_test("k"), None)
            .unwrap();
        outcome.validate().unwrap();
        assert_eq!(*fake.posts.lock().unwrap(), 1);
        assert_eq!(
            fake.poll_urls.lock().unwrap().as_slice(),
            ["https://api.async-image.test/v1/get_result?id=job-1"]
        );
    }

    #[test]
    fn a_legacy_fallback_checkpoint_cannot_authorize_polling_the_substitute_host() {
        let first = Fake::new(accepted(), vec![]);
        let AdapterSubmission::Pending(mut operation) = engine(first)
            .submit(&request(), &input(), &secret_for_test("k"), None)
            .unwrap()
        else {
            panic!("expected a pending job");
        };
        operation.polling_host = "api.async-image.test".into();
        let recovery = operation.polling_recovery.as_mut().unwrap();
        recovery.normalized_host = None;
        recovery.validation_reason = Some("host_not_allowlisted".into());
        let resumed = Fake::new(Value::Null, vec![ready()]);
        let failure = engine(resumed.clone())
            .poll(&request(), &input(), &secret_for_test("k"), &operation)
            .unwrap_err();
        assert_eq!(failure.code, "polling_origin_rejected");
        assert!(resumed.poll_urls.lock().unwrap().is_empty());
        assert_eq!(*resumed.posts.lock().unwrap(), 0);
    }

    #[test]
    fn only_a_pure_host_rejection_can_pass_reinspection_under_current_host_policy() {
        // Exercise the engine's recovery gate only. Updating an active pack
        // must still satisfy the catalog's independent frozen-digest checks.
        let source = PACK.replace(
            "\"api.us.async-image.test\"",
            "\"api.us.async-image.test\", \"api.future.async-image.test\"",
        );
        let current_pack = Arc::new(Pack::from_toml_str(&source).unwrap());
        for (path, reason) in [
            ("/v1/get_result?id=job-1", "host_not_allowlisted"),
            ("/v2/other?id=job-1", "path_contract_mismatch"),
            ("/v1/get_result?id=another-job", "query_contract_mismatch"),
        ] {
            let mut body = accepted();
            body["polling_url"] = json!(format!("https://api.future.async-image.test{path}"));
            let first = Fake::new(body, vec![]);
            let AdapterSubmission::Pending(operation) = engine(first.clone())
                .submit(&request(), &input(), &secret_for_test("k"), None)
                .unwrap()
            else {
                panic!("accepted job must remain checkpointable");
            };
            assert_eq!(*first.posts.lock().unwrap(), 1);
            let recovery = operation.polling_recovery.as_ref().unwrap();
            assert_eq!(recovery.validation_reason.as_deref(), Some(reason));
            assert_eq!(
                recovery.normalized_host.as_deref(),
                Some(operation.polling_host.as_str())
            );
            let stored: AsyncProviderOperation =
                serde_json::from_str(&serde_json::to_string(&operation).unwrap()).unwrap();
            let resumed = Fake::new(Value::Null, vec![ready()]);
            let result = AsyncPollEngine::new(
                current_pack.clone(),
                "image-v1",
                resumed.clone(),
                MAX_ARTIFACT,
            )
            .unwrap()
            .poll(&request(), &input(), &secret_for_test("k"), &stored);
            assert_eq!(*resumed.posts.lock().unwrap(), 0);
            if reason == "host_not_allowlisted" {
                result.unwrap().validate().unwrap();
                assert_eq!(
                    resumed.poll_urls.lock().unwrap().as_slice(),
                    ["https://api.future.async-image.test/v1/get_result?id=job-1"]
                );
            } else {
                let failure = result.unwrap_err();
                assert_eq!(failure.code, "polling_origin_rejected");
                assert_eq!(failure.spend_disposition, SpendDisposition::Reconcile);
                assert!(resumed.poll_urls.lock().unwrap().is_empty());
                assert!(resumed.artifact_urls.lock().unwrap().is_empty());
            }
            assert_eq!(stored.deadline_unix_ms, operation.deadline_unix_ms);
        }
    }

    #[test]
    fn declared_query_keys_keep_their_supported_shape_and_evidence_bound() {
        for query in [
            BTreeMap::from([("job.id".to_owned(), "{{job_id}}".to_owned())]),
            std::iter::once(("id".to_owned(), "{{job_id}}".to_owned()))
                .chain((0..9).map(|index| (format!("key{index}"), "value".to_owned())))
                .collect(),
        ] {
            let mut document: toml::Value = toml::from_str(PACK).unwrap();
            document["poll"]["query"] = toml::Value::try_from(&query).unwrap();
            let pack = Arc::new(Pack::from_toml_str(&toml::to_string(&document).unwrap()).unwrap());
            let url = pack.poll_url("api.eu.async-image.test", "job-1").unwrap();
            let mut body = accepted();
            body["polling_url"] = json!(url.as_str());
            let fake = Fake::new(body, vec![ready()]);
            let engine =
                AsyncPollEngine::new(pack, "image-v1", fake.clone(), MAX_ARTIFACT).unwrap();
            let AdapterSubmission::Pending(operation) = engine
                .submit(
                    &request(),
                    &input(),
                    &secret_for_test("secret-canary"),
                    None,
                )
                .unwrap()
            else {
                panic!("expected accepted job");
            };
            assert!(
                operation
                    .polling_recovery
                    .as_ref()
                    .unwrap()
                    .query_keys
                    .len()
                    <= 8
            );
            engine
                .poll(
                    &request(),
                    &input(),
                    &secret_for_test("secret-canary"),
                    &operation,
                )
                .unwrap()
                .validate()
                .unwrap();
            assert_eq!(*fake.posts.lock().unwrap(), 1);
            assert_eq!(fake.poll_urls.lock().unwrap().as_slice(), [url.as_str()]);
        }
    }

    #[test]
    fn job_statuses_map_to_release_or_reconciliation() {
        let run = |polls: Vec<Result<TransportResponse, TransportFailure>>| {
            let fake = Fake {
                polls: Arc::new(Mutex::new(polls.into_iter().collect())),
                ..Fake::new(accepted(), vec![])
            };
            engine(fake)
                .invoke(&request(), &input(), &secret_for_test("k"), None)
                .unwrap_err()
        };
        let moderated = run(vec![ok(
            json!({"id": "job-1", "status": "Content Moderated"}),
        )]);
        assert_eq!(
            (moderated.code.as_str(), moderated.spend_disposition),
            ("provider_content_moderated", SpendDisposition::Release)
        );
        assert_eq!(moderated.evidence.operation_id.as_deref(), Some("job-1"));
        for (polls, code) in [
            (
                vec![ok(json!({"id": "job-1", "status": "Task not found"}))],
                "provider_task_not_found",
            ),
            (
                vec![ok(json!({"id": "job-1", "status": "Exploded"}))],
                "malformed_response",
            ),
            (
                vec![ok(json!({"id": "job-2", "status": "Ready"}))],
                "provider_operation_identity_mismatch",
            ),
            (vec![status(404, Value::Null)], "provider_rejected"),
            (vec![status(502, Value::Null)], "provider_failure"),
            (
                vec![Err(TransportFailure::UnknownOutcome { request_id: None })],
                "timeout_unknown_outcome",
            ),
        ] {
            let failure = run(polls);
            assert_eq!(failure.code, code);
            assert_eq!(
                failure.spend_disposition,
                SpendDisposition::Reconcile,
                "{code}"
            );
            assert_eq!(
                failure.evidence.operation_id.as_deref(),
                Some("job-1"),
                "{code}"
            );
        }

        // A job that expired before a restart is never polled again.
        let mut stale = AsyncProviderOperation {
            provider_request_id: None,
            provider_operation_id: "job-1".into(),
            polling_host: "api.async-image.test".into(),
            polling_recovery: None,
            deadline_unix_ms: 1,
        };
        let fake = Fake::new(Value::Null, vec![ready()]);
        let urls = fake.poll_urls.clone();
        let failure = engine(fake)
            .poll(&request(), &input(), &secret_for_test("k"), &stale)
            .unwrap_err();
        assert_eq!(failure.code, "timeout_unknown_outcome");
        assert!(urls.lock().unwrap().is_empty());
        // A checkpoint naming a host the pack does not allow is refused.
        stale.deadline_unix_ms = InvocationDeadline::from_timeout(Duration::from_secs(60))
            .unwrap()
            .unix_millis();
        stale.polling_host = "attacker.example".into();
        let failure = engine(Fake::new(Value::Null, vec![ready()]))
            .poll(&request(), &input(), &secret_for_test("k"), &stale)
            .unwrap_err();
        assert_eq!(failure.code, "polling_origin_rejected");
    }

    #[test]
    fn a_job_ready_at_submission_completes_without_polling() {
        let fake = Fake::new(ready(), vec![]);
        let urls = fake.poll_urls.clone();
        let outcome = engine(fake)
            .invoke(&request(), &input(), &secret_for_test("k"), None)
            .unwrap();
        assert!(urls.lock().unwrap().is_empty());
        assert_eq!(outcome.artifacts.len(), 1);
        assert_eq!(outcome.provider_operation_id.as_deref(), Some("job-1"));
    }

    #[test]
    fn polls_stop_when_the_observer_cannot_record_them() {
        struct Refuse;
        impl ProviderTransportObserver for Refuse {
            fn record(&self, _: ProviderTransportInteraction) -> bool {
                false
            }
        }
        let fake = Fake::new(accepted(), vec![ready()]);
        let urls = fake.poll_urls.clone();
        let failure = engine(fake)
            .invoke_observed(&request(), &input(), &secret_for_test("k"), None, &Refuse)
            .unwrap_err();
        assert_eq!(failure.code, "provider_transport_evidence_unavailable");
        assert_eq!(failure.spend_disposition, SpendDisposition::Reconcile);
        assert!(urls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_malformed_reported_cost_goes_to_reconciliation() {
        let mut body = ready();
        body["cost"] = json!("free");
        let outcome = engine(Fake::new(body, vec![]))
            .invoke(&request(), &input(), &secret_for_test("k"), None)
            .unwrap();
        assert_eq!(
            outcome.billing_failure.as_deref(),
            Some("pack_response_cost_invalid")
        );
        assert!(outcome.actual_vendor_cost.is_none());
        assert_eq!(outcome.provider_operation_id.as_deref(), Some("job-1"));
        assert_eq!(outcome.artifacts.len(), 1);
    }
}
