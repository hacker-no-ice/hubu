//! Runnable HTTP and Temporal process composition.
//!
//! Provider-specific activity implementations are supplied by the executable
//! that owns them. This module owns the process-level invariant that the HTTP
//! API is never served without a live Temporal worker and that both share the
//! same repository and scheduler.

use crate::{
    artifact::ArtifactService,
    execution::{Execution, Repository},
    http::{Api, AuthenticatedCaller, HttpResponse},
    hubu::SpendAuthorizationResolver,
    lifecycle::{AdmissionRoute, DependencyName, DependencyProbeOutcome, LifecycleReason},
    provider::{
        contract::{
            enforce_cost, vendor_idempotency_key, AdapterOutcome, AdapterSubmission,
            AsyncProviderOperation, InputImageSource, NoInputImages, NormalizedRequest,
            PricingSnapshot, ProviderFailure, ProviderTransportInteraction,
            ProviderTransportObserver, SpendDisposition,
        },
        flux_contract,
        registry::ValidatedProviderCatalog,
    },
    reference::{EditInputImages, ReferenceLibrary},
    secrets::{MacOsKeychain, SecretProvider},
    temporal::{
        start_worker_with_config, temporal_is_reachable, worker_is_polling, DurableExecutionRunner,
        ExecutionScheduler, PersistedExecutionRunner, StartedTemporalWorker, TemporalWorkerConfig,
    },
    workflow::{
        ActivityError as WorkflowActivityError, ArtifactActivities, HubuActivities, ProviderAccess,
        ProviderActivities, ProviderArtifact, ProviderSubmission, ProviderSuccess,
    },
};
use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{header, HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use futures::future::{select, Either};
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    future::Future,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use temporalio_client::{tonic::Code, Client};
use temporalio_sdk::Runtime;
use thiserror::Error;
use tokio::time::Instant;

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
pub const DEPENDENCY_FAILURE_GRACE: Duration = Duration::from_secs(30);

/// Generic bridge from a frozen execution to its startup-bound adapter.
/// Selection is exact: this dispatcher never routes, falls back, or invokes a
/// second provider for one execution.
pub struct GenericProviderActivities {
    repository: Repository,
    providers: ValidatedProviderCatalog,
    secrets: Arc<dyn SecretProvider>,
    hubu: Arc<dyn HubuActivities + Send + Sync>,
    /// Where edit requests load their input images; without it, a request
    /// that references one is released before anything is sent.
    input_artifacts: Option<ArtifactService>,
    /// The operator's reference folder, when one is configured.
    reference_images: Option<ReferenceLibrary>,
}

impl GenericProviderActivities {
    pub fn production(
        repository: Repository,
        providers: ValidatedProviderCatalog,
        hubu: Arc<dyn HubuActivities + Send + Sync>,
    ) -> Self {
        Self::new(repository, providers, Arc::new(MacOsKeychain), hubu)
    }

    pub fn new(
        repository: Repository,
        providers: ValidatedProviderCatalog,
        secrets: Arc<dyn SecretProvider>,
        hubu: Arc<dyn HubuActivities + Send + Sync>,
    ) -> Self {
        Self {
            repository,
            providers,
            secrets,
            hubu,
            input_artifacts: None,
            reference_images: None,
        }
    }

    fn observer<'a>(
        &'a self,
        execution: &'a Execution,
        attempt_id: &'a str,
        access: ProviderAccess,
    ) -> DurableProviderTransportObserver<'a> {
        DurableProviderTransportObserver {
            repository: &self.repository,
            attempt_id,
            access,
            execution,
            hubu: self.hubu.as_ref(),
            refusal: std::sync::OnceLock::new(),
        }
    }

    /// Load edit requests' input images from `artifacts`, scoped to each
    /// execution's account.
    pub fn with_input_artifacts(mut self, artifacts: ArtifactService) -> Self {
        self.input_artifacts = Some(artifacts);
        self
    }

    /// Also load edit requests' pinned reference images from `references`.
    pub fn with_reference_images(mut self, references: Option<ReferenceLibrary>) -> Self {
        self.reference_images = references;
        self
    }

    /// Send `f` the input images `execution`'s account may reference.
    fn with_input_images<R>(
        &self,
        execution: &Execution,
        f: impl FnOnce(&dyn InputImageSource) -> R,
    ) -> R {
        match &self.input_artifacts {
            Some(artifacts) => f(&EditInputImages {
                artifacts: artifacts.input_images(&execution.account_id),
                references: self.reference_images.as_ref(),
            }),
            None => f(&NoInputImages),
        }
    }

    fn selected<'a>(
        &'a self,
        execution: &Execution,
    ) -> Result<
        (
            &'a crate::provider_targets::ProviderConfigVersion,
            &'a crate::provider::registry::BoundAdapter,
            NormalizedRequest,
            Value,
        ),
        WorkflowActivityError,
    > {
        let key = crate::provider_targets::TargetKey::new(
            &execution.workload_type,
            &execution.provider,
            &execution.adapter,
            &execution.model,
        )
        .map_err(|_| WorkflowActivityError::Proven("provider_target_unavailable".into()))?;
        if execution.target != key.canonical_name()
            || execution.config_version != execution.provider_config_version
        {
            return Err(WorkflowActivityError::Proven(
                "provider_target_mismatch".into(),
            ));
        }
        let (target, adapter) = self
            .providers
            .resolve_persisted(
                &key,
                &execution.provider_config_version,
                &execution.provider_config_digest,
            )
            .map_err(|_| WorkflowActivityError::Proven("provider_target_unavailable".into()))?;
        let snapshot: PricingSnapshot = serde_json::from_value(execution.pricing_snapshot.clone())
            .map_err(|_| WorkflowActivityError::Proven("pricing_snapshot_invalid".into()))?;
        // Multi-component pricing is safe only for pack targets: their engines
        // re-derive every priced quantity from bounded, validated parameters
        // and refuse a request that differs from the one rebuilt here.
        if !(snapshot.is_image_only() || target.pack().is_some())
            || snapshot.provider != target.provider
            || snapshot.model != target.model
            || i64::from(snapshot.schema_version) != execution.pricing_schema_version
        {
            return Err(WorkflowActivityError::Proven(
                "pricing_snapshot_invalid".into(),
            ));
        }
        enforce_cost(
            &snapshot,
            execution.authorized_units,
            &execution.authorization_currency,
        )
        .map_err(|_| WorkflowActivityError::Proven("authorization_invalid".into()))?;
        let selector = snapshot.selector.clone().unwrap_or_default();
        let image_size = selector.image_size().map(str::to_owned);
        let mut normalized_input = execution.normalized_input.clone();
        let output_dimensions = match snapshot.output_dimensions.clone() {
            Some(dimensions) => Some(dimensions),
            None if target.provider == flux_contract::PROVIDER_ID
                && target.adapter == flux_contract::ADAPTER_ID
                && target.model == flux_contract::MODEL_ID =>
            {
                Some(
                    flux_contract::bind_legacy_output_dimensions(
                        image_size.as_deref().ok_or_else(|| {
                            WorkflowActivityError::Proven("pricing_snapshot_invalid".into())
                        })?,
                        &mut normalized_input,
                    )
                    .map_err(map_contract_error)?,
                )
            }
            None => None,
        };
        // Rebuild exactly the request that was priced: every frozen quantity
        // and the full selector that picked the rule.
        let mut request = NormalizedRequest::new(snapshot.provider.clone(), snapshot.model.clone())
            .with_workload(&execution.workload_type)
            .with_output_dimensions(output_dimensions);
        request.selector = selector;
        for component in &snapshot.components {
            if let Some(name) = component.unit.quantity_name() {
                request.set_quantity(name, Some(component.quantity));
            }
        }
        Ok((target, adapter, request, normalized_input))
    }
}

impl ProviderActivities for GenericProviderActivities {
    fn preflight(&self, execution: &Execution) -> Result<(), WorkflowActivityError> {
        let (target, adapter, request, normalized_input) = self.selected(execution)?;
        if target.pack().is_some() {
            // A pack engine checks the input against the pack's own bounded
            // parameters in `preflight_input`, which may go beyond the
            // image-generation input shape.
            if execution.input_schema_version != 1 {
                return Err(map_contract_error(
                    crate::provider_contract::ContractError::IndeterminableCost,
                ));
            }
        } else {
            crate::provider_contract::validate_image_input_versioned(
                &request,
                &normalized_input,
                execution.input_schema_version,
            )
            .map_err(map_contract_error)?;
        }
        adapter
            .preflight_input(&request, &normalized_input)
            .map_err(map_contract_error)?;
        // Every input image must still load before the claim is taken.
        if let Some(pack) = self.providers.pack(target) {
            self.with_input_images(execution, |images| {
                pack.input_artifact_ids(&normalized_input)
                    .iter()
                    .try_for_each(|id| images.load(id).map(drop))
            })
            .map_err(map_contract_error)?;
        }
        // No provider secret lookup before the signed claim is verified.
        Ok(())
    }

    fn invoke(
        &self,
        execution: &Execution,
        attempt_id: &str,
    ) -> Result<ProviderSuccess, WorkflowActivityError> {
        let (target, adapter, request, normalized_input) = self.selected(execution)?;
        let observer = self.observer(execution, attempt_id, ProviderAccess::Submit);
        let secret = crate::secrets::resolve_selected(self.secrets.as_ref(), target)
            .map_err(|error| WorkflowActivityError::Proven(error.provider_code().into()))?;
        let idempotency_key = ValidatedProviderCatalog::needs_stable_idempotency_key(target)
            .then(|| {
                vendor_idempotency_key(
                    &target.provider,
                    &target.model,
                    &execution.account_id,
                    &execution.operation_key,
                )
            })
            .transpose()
            .map_err(map_contract_error)?;
        let outcome = adapter
            .invoke_observed(
                &request,
                &normalized_input,
                &secret,
                idempotency_key.as_deref(),
                &observer,
            )
            .map_err(|failure| observer.failure(failure))?;
        normalize_provider_success(outcome)
    }

    fn submit(
        &self,
        execution: &Execution,
        attempt_id: &str,
    ) -> Result<ProviderSubmission, WorkflowActivityError> {
        let (target, adapter, request, normalized_input) = self.selected(execution)?;
        let observer = self.observer(execution, attempt_id, ProviderAccess::Submit);
        let secret = crate::secrets::resolve_selected(self.secrets.as_ref(), target)
            .map_err(|error| WorkflowActivityError::Proven(error.provider_code().into()))?;
        let idempotency_key = ValidatedProviderCatalog::needs_stable_idempotency_key(target)
            .then(|| {
                vendor_idempotency_key(
                    &target.provider,
                    &target.model,
                    &execution.account_id,
                    &execution.operation_key,
                )
            })
            .transpose()
            .map_err(map_contract_error)?;
        let submission = self
            .with_input_images(execution, |images| {
                adapter.submit_with_inputs(
                    &request,
                    &normalized_input,
                    images,
                    &secret,
                    idempotency_key.as_deref(),
                    &observer,
                )
            })
            .map_err(|failure| observer.failure(failure))?;
        normalize_provider_submission(submission)
    }

    fn poll_existing(
        &self,
        execution: &Execution,
        attempt_id: &str,
        operation: &AsyncProviderOperation,
    ) -> Result<ProviderSuccess, WorkflowActivityError> {
        let (target, adapter, request, normalized_input) = self
            .selected(execution)
            .map_err(|error| reconcile_local_poll_failure(error, operation))?;
        let observer = self.observer(execution, attempt_id, ProviderAccess::Poll);
        let secret = crate::secrets::resolve_selected(self.secrets.as_ref(), target)
            .map_err(|error| WorkflowActivityError::Proven(error.provider_code().into()))
            .map_err(|error| reconcile_local_poll_failure(error, operation))?;
        let outcome = adapter
            .poll_observed(&request, &normalized_input, &secret, operation, &observer)
            .map_err(|failure| observer.failure(failure))?;
        normalize_provider_success(outcome)
            .map_err(|error| reconcile_local_poll_failure(error, operation))
    }
}

struct DurableProviderTransportObserver<'a> {
    repository: &'a Repository,
    attempt_id: &'a str,
    access: ProviderAccess,
    execution: &'a Execution,
    hubu: &'a (dyn HubuActivities + Send + Sync),
    refusal: std::sync::OnceLock<String>,
}

impl DurableProviderTransportObserver<'_> {
    // An adapter can sleep between polls or load edit images for a long
    // time. Recheck the live claim at each actual transport boundary.
    fn permitted(&self) -> bool {
        if self.refusal.get().is_some() {
            return false;
        }
        // Only poll_existing has a durable submitted-operation checkpoint.
        // An inline download during submit still needs the original grant.
        let check = match self.access {
            ProviderAccess::Submit => self.hubu.validate_claim(self.execution),
            ProviderAccess::Poll => self
                .hubu
                .verify_provider_access(self.execution, ProviderAccess::Poll),
        };
        if let Err(error) = check {
            let _ = self
                .refusal
                .set(crate::workflow::activity_error_code(error));
            return false;
        }
        true
    }

    fn failure(&self, failure: ProviderFailure) -> WorkflowActivityError {
        if let Some(code) = self.refusal.get() {
            // Never release or resubmit when a transport guard refuses work.
            return WorkflowActivityError::AmbiguousWithEvidence {
                code: code.clone(),
                request_id: failure.evidence.request_id,
                operation_id: failure.evidence.operation_id,
            };
        }
        map_provider_failure(failure)
    }
}

impl ProviderTransportObserver for DurableProviderTransportObserver<'_> {
    fn allow_submission(&self) -> bool {
        matches!(self.access, ProviderAccess::Submit) && self.permitted()
    }
    fn record(&self, interaction: ProviderTransportInteraction) -> bool {
        if !self.permitted() {
            return false;
        }
        match interaction {
            ProviderTransportInteraction::Poll => {
                self.repository.record_provider_poll(self.attempt_id)
            }
            ProviderTransportInteraction::ArtifactFetch => {
                self.repository.record_artifact_fetch(self.attempt_id)
            }
        }
        .is_ok()
    }
}

fn reconcile_local_poll_failure(
    error: WorkflowActivityError,
    operation: &AsyncProviderOperation,
) -> WorkflowActivityError {
    let code = match error {
        WorkflowActivityError::Proven(code)
        | WorkflowActivityError::Ambiguous(code)
        | WorkflowActivityError::ProvenWithEvidence { code, .. }
        | WorkflowActivityError::AmbiguousWithEvidence { code, .. } => code,
    };
    WorkflowActivityError::AmbiguousWithEvidence {
        code,
        request_id: operation.provider_request_id.clone(),
        operation_id: Some(operation.provider_operation_id.clone()),
    }
}

fn normalize_provider_submission(
    submission: AdapterSubmission,
) -> Result<ProviderSubmission, WorkflowActivityError> {
    match submission {
        AdapterSubmission::Complete(outcome) => {
            normalize_provider_success(outcome).map(ProviderSubmission::Complete)
        }
        AdapterSubmission::Pending(operation) => {
            if operation.validate().is_err() {
                // The rejected object has not passed the compact evidence
                // allowlist, so none of its fields may enter persistence.
                return Err(WorkflowActivityError::Ambiguous(
                    "invalid_provider_operation".into(),
                ));
            }
            Ok(ProviderSubmission::Pending(operation))
        }
    }
}

fn map_contract_error(error: crate::provider_contract::ContractError) -> WorkflowActivityError {
    let code = match error {
        crate::provider_contract::ContractError::Provider { code } => code,
        _ => "provider_contract_failure".into(),
    };
    WorkflowActivityError::Proven(code)
}

fn map_provider_failure(failure: ProviderFailure) -> WorkflowActivityError {
    match failure.spend_disposition {
        SpendDisposition::Release
            if failure.submission_diagnostic.is_some()
                || failure.evidence.request_id.is_some()
                || failure.evidence.operation_id.is_some() =>
        {
            WorkflowActivityError::ProvenWithEvidence {
                submission_diagnostic: failure.submission_diagnostic,
                code: failure.code,
                request_id: failure.evidence.request_id,
                operation_id: failure.evidence.operation_id,
            }
        }
        SpendDisposition::Release => WorkflowActivityError::Proven(failure.code),
        SpendDisposition::Reconcile
            if failure.evidence.request_id.is_some() || failure.evidence.operation_id.is_some() =>
        {
            WorkflowActivityError::AmbiguousWithEvidence {
                code: failure.code,
                request_id: failure.evidence.request_id,
                operation_id: failure.evidence.operation_id,
            }
        }
        SpendDisposition::Reconcile => WorkflowActivityError::Ambiguous(failure.code),
    }
}

fn normalize_provider_success(
    outcome: AdapterOutcome,
) -> Result<ProviderSuccess, WorkflowActivityError> {
    if outcome.validate().is_err() {
        return Err(WorkflowActivityError::Ambiguous(
            "invalid_provider_success".into(),
        ));
    }
    Ok(ProviderSuccess {
        billing_failure: outcome.billing_failure,
        request_id: outcome.provider_request_id,
        operation_id: outcome.provider_operation_id,
        usage: outcome
            .usage
            .ok_or_else(|| WorkflowActivityError::Ambiguous("invalid_provider_success".into()))?,
        actual_vendor_cost: outcome.actual_vendor_cost,
        artifacts: outcome
            .artifacts
            .into_iter()
            .map(|artifact| ProviderArtifact {
                media_type: artifact.media_type,
                bytes: artifact.bytes,
            })
            .collect(),
    })
}

pub struct ArtifactServiceActivities {
    service: ArtifactService,
    now: Arc<dyn Fn() -> String + Send + Sync>,
}

impl ArtifactServiceActivities {
    pub fn new(service: ArtifactService, now: impl Fn() -> String + Send + Sync + 'static) -> Self {
        Self {
            service,
            now: Arc::new(now),
        }
    }
}

impl ArtifactActivities for ArtifactServiceActivities {
    fn preflight(&self) -> Result<(), WorkflowActivityError> {
        self.service
            .preflight()
            .map_err(|_| WorkflowActivityError::Proven("artifact_preflight_failed".into()))
    }

    fn persist(
        &self,
        execution: &Execution,
        attempt_id: &str,
        artifacts: &[ProviderArtifact],
    ) -> Result<(), WorkflowActivityError> {
        for artifact in artifacts {
            self.service
                .store_image(
                    &execution.execution_id,
                    Some(attempt_id),
                    &artifact.media_type,
                    &artifact.bytes,
                    &(self.now)(),
                )
                .map_err(|_| WorkflowActivityError::Proven("artifact_policy_failure".into()))?;
        }
        Ok(())
    }
}

/// Compose every startup-bound provider and artifact activities into one runner.
pub fn provider_execution_runner(
    repository: Repository,
    hubu: Arc<dyn HubuActivities + Send + Sync>,
    artifacts: ArtifactService,
    providers: ValidatedProviderCatalog,
    secrets: Arc<dyn SecretProvider>,
    now: impl Fn() -> String + Send + Sync + Clone + 'static,
) -> Arc<dyn DurableExecutionRunner> {
    let artifact_now = now.clone();
    Arc::new(PersistedExecutionRunner::new(
        repository.clone(),
        hubu.clone(),
        Arc::new(
            GenericProviderActivities::new(repository, providers, secrets, hubu)
                .with_input_artifacts(artifacts.clone()),
        ),
        Arc::new(ArtifactServiceActivities::new(artifacts, artifact_now)),
        now,
    ))
}

pub fn production_provider_execution_runner(
    repository: Repository,
    hubu: Arc<dyn HubuActivities + Send + Sync>,
    artifacts: ArtifactService,
    providers: ValidatedProviderCatalog,
    now: impl Fn() -> String + Send + Sync + Clone + 'static,
) -> Arc<dyn DurableExecutionRunner> {
    provider_execution_runner(
        repository,
        hubu,
        artifacts,
        providers,
        Arc::new(MacOsKeychain),
        now,
    )
}

pub trait Authenticator: Send + Sync + 'static {
    /// Validate the installation-scoped service capability.
    fn authenticate(&self, headers: &HeaderMap)
        -> Result<AuthenticatedCaller, AuthenticationError>;
}

#[derive(Clone, Copy, Debug, Error)]
#[error("request authentication failed")]
pub struct AuthenticationError;

pub struct ApplicationDependencies {
    pub repository: Repository,
    pub artifacts: ArtifactService,
    pub providers: ValidatedProviderCatalog,
    pub hubu: Arc<dyn HubuActivities + Send + Sync>,
    pub hubu_authorizations: Arc<dyn SpendAuthorizationResolver + Send + Sync>,
    pub secrets: Arc<dyn SecretProvider>,
    pub provider_activities: Option<Arc<dyn ProviderActivities + Send + Sync>>,
    pub artifact_activities: Option<Arc<dyn ArtifactActivities + Send + Sync>>,
    pub temporal_runtime: Arc<Runtime>,
    pub temporal_client: Client,
    pub temporal_worker: TemporalWorkerConfig,
    pub temporal_namespace: String,
    pub temporal_startup_timeout: Duration,
    pub dependency_check_interval: Duration,
    pub dependency_failure_grace: Duration,
    pub maximum_spend_minor: i64,
    pub dependency_checker: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub worker_drain_timeout: Duration,
    pub authenticator: Arc<dyn Authenticator>,
    pub now: Arc<dyn Fn() -> String + Send + Sync>,
    /// The operator's reference folder, when one is configured.
    pub reference_images: Option<ReferenceLibrary>,
}

#[derive(Clone)]
struct ApplicationState {
    api: Api,
    authenticator: Arc<dyn Authenticator>,
    ready: Arc<AtomicBool>,
    hubu_ready: Arc<AtomicBool>,
}

/// Bind the v1 HTTP surface and poll the Temporal execution queue until shutdown.
///
/// Startup is ordered deliberately: the worker must successfully initialize
/// before the listener begins accepting execution requests.
pub async fn serve<F>(
    listener: tokio::net::TcpListener,
    dependencies: ApplicationDependencies,
    shutdown: F,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    F: Future<Output = ()> + Send + 'static,
{
    let redaction_attestation_secrets = dependencies.secrets.clone();
    let provider = dependencies.provider_activities.unwrap_or_else(|| {
        Arc::new(
            GenericProviderActivities::new(
                dependencies.repository.clone(),
                dependencies.providers.clone(),
                dependencies.secrets.clone(),
                dependencies.hubu.clone(),
            )
            .with_input_artifacts(dependencies.artifacts.clone())
            .with_reference_images(dependencies.reference_images.clone()),
        )
    });
    let artifacts = dependencies.artifact_activities.unwrap_or_else(|| {
        let now = dependencies.now.clone();
        Arc::new(ArtifactServiceActivities::new(
            dependencies.artifacts.clone(),
            move || now(),
        ))
    });
    let execution_runner: Arc<dyn DurableExecutionRunner> =
        Arc::new(PersistedExecutionRunner::new(
            dependencies.repository.clone(),
            dependencies.hubu,
            provider,
            artifacts,
            {
                let now = dependencies.now.clone();
                move || now()
            },
        ));
    let temporal_client = dependencies.temporal_client.clone();
    let task_queue = dependencies.temporal_worker.task_queue.clone();
    let mut worker = start_worker_with_config(
        dependencies.temporal_runtime,
        dependencies.temporal_client,
        execution_runner,
        dependencies.temporal_worker,
    )?;
    if let Err(error) = wait_for_worker_polling(
        &temporal_client,
        &dependencies.temporal_namespace,
        &task_queue,
        dependencies.temporal_startup_timeout,
    )
    .await
    {
        worker.shutdown();
        worker.join()?;
        return Err(error);
    }
    for execution_id in dependencies.repository.list_nonterminal_execution_ids()? {
        if let Err(error) = worker.scheduler.schedule(&execution_id) {
            worker.shutdown();
            worker.join()?;
            return Err(std::io::Error::other(error).into());
        }
    }
    let api = Api::new_with_authorization_resolver(
        dependencies.repository,
        dependencies.artifacts,
        dependencies.providers,
        worker.scheduler.clone(),
        dependencies.maximum_spend_minor,
        dependencies.hubu_authorizations,
        move || (dependencies.now)(),
    )
    .with_redaction_attestation_secrets(redaction_attestation_secrets)
    .with_reference_images(dependencies.reference_images);
    let ready = Arc::new(AtomicBool::new(true));
    let hubu_ready = Arc::new(AtomicBool::new(true));
    let state = ApplicationState {
        api,
        authenticator: dependencies.authenticator,
        ready: ready.clone(),
        hubu_ready: hubu_ready.clone(),
    };
    let completion = worker.take_completion();
    let supervised_ready = ready.clone();
    let dependency_ready = ready.clone();
    let supervised_shutdown = async move {
        let reason = wait_for_shutdown(
            shutdown,
            completion,
            monitor_temporal(
                temporal_client,
                dependencies.temporal_namespace,
                task_queue,
                dependencies.dependency_check_interval,
                dependencies.dependency_failure_grace,
                dependencies.dependency_checker,
                (dependency_ready, hubu_ready),
            ),
            supervised_ready,
        )
        .await;
        crate::lifecycle::log(reason);
    };
    let result = axum::serve(listener, Router::new().fallback(dispatch).with_state(state))
        .with_graceful_shutdown(supervised_shutdown)
        .await;
    ready.store(false, Ordering::SeqCst);
    stop_worker(worker, dependencies.worker_drain_timeout).await?;
    result.map_err(Into::into)
}

async fn wait_for_worker_polling(
    client: &Client,
    namespace: &str,
    task_queue: &str,
    timeout: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if worker_is_polling(client, namespace, task_queue)
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(std::io::Error::other(
                "Temporal worker did not begin polling before startup deadline",
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn monitor_temporal(
    client: Client,
    namespace: String,
    task_queue: String,
    interval: Duration,
    failure_grace: Duration,
    dependency_checker: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    (ready, hubu_ready): (Arc<AtomicBool>, Arc<AtomicBool>),
) -> Infallible {
    // The listener is exposed only after both Temporal polling and Hubu
    // compatibility have been positively proved during startup. Seed those
    // proofs explicitly so an inconclusive runtime cancellation can preserve,
    // but can never create, readiness.
    let mut temporal_health = DependencyHealthTracker::from_positive_proof();
    let mut hubu_health = DependencyHealthTracker::from_positive_proof();
    let probe_interval = dependency_probe_interval(interval, failure_grace);
    loop {
        tokio::time::sleep(probe_interval).await;
        let (temporal_sample, grpc_code) =
            temporal_probe_sample(temporal_is_reachable(&client, &namespace, &task_queue).await);
        record_dependency_sample(
            &mut temporal_health,
            DependencyName::Temporal,
            temporal_sample,
            grpc_code.as_deref(),
            Instant::now(),
            failure_grace,
        );
        update_dependency_readiness(&ready, &temporal_health, &hubu_health);

        let dependencies_ready = match dependency_checker.as_ref() {
            Some(checker) => {
                let checker = checker.clone();
                tokio::task::spawn_blocking(move || checker())
                    .await
                    .unwrap_or(false)
            }
            None => true,
        };
        record_dependency_sample(
            &mut hubu_health,
            DependencyName::Hubu,
            if dependencies_ready {
                DependencySample::Healthy
            } else {
                DependencySample::Unhealthy
            },
            None,
            Instant::now(),
            failure_grace,
        );
        hubu_ready.store(hubu_health.is_ready(), Ordering::SeqCst);
        update_dependency_readiness(&ready, &temporal_health, &hubu_health);
    }
}

fn dependency_probe_interval(interval: Duration, failure_grace: Duration) -> Duration {
    interval.min(failure_grace)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DependencySample {
    Healthy,
    Unhealthy,
    Cancelled,
    Indeterminate,
}

fn temporal_probe_sample(
    result: Result<(), temporalio_client::tonic::Status>,
) -> (DependencySample, Option<String>) {
    match result {
        Ok(()) => (DependencySample::Healthy, None),
        Err(error) => {
            let code = error.code();
            (
                if code == Code::Cancelled {
                    DependencySample::Cancelled
                } else {
                    DependencySample::Indeterminate
                },
                Some(format!("{code:?}").to_ascii_lowercase()),
            )
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DependencyHealthObservation {
    Healthy,
    Degraded {
        report_transition: bool,
        failures: u32,
    },
    Recovered {
        failures: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DependencyReadiness {
    Unproven,
    Ready,
    Withdrawn,
}

struct DependencyHealthTracker {
    readiness: DependencyReadiness,
    failure_started_at: Option<Instant>,
    consecutive_failures: u32,
}

impl DependencyHealthTracker {
    #[cfg(test)]
    fn unproven() -> Self {
        Self {
            readiness: DependencyReadiness::Unproven,
            failure_started_at: None,
            consecutive_failures: 0,
        }
    }

    fn from_positive_proof() -> Self {
        Self {
            readiness: DependencyReadiness::Ready,
            failure_started_at: None,
            consecutive_failures: 0,
        }
    }

    fn is_ready(&self) -> bool {
        self.readiness == DependencyReadiness::Ready
    }

    fn observe(
        &mut self,
        sample: DependencySample,
        now: Instant,
        failure_grace: Duration,
    ) -> DependencyHealthObservation {
        if sample == DependencySample::Healthy {
            let failures = self.consecutive_failures;
            let was_unproven = self.readiness == DependencyReadiness::Unproven;
            self.readiness = DependencyReadiness::Ready;
            self.failure_started_at = None;
            self.consecutive_failures = 0;
            return if failures == 0 || was_unproven {
                DependencyHealthObservation::Healthy
            } else {
                DependencyHealthObservation::Recovered { failures }
            };
        }

        let was_ready = self.is_ready();
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let failure_started_at = *self.failure_started_at.get_or_insert(now);
        // Only a transport cancellation may retain a prior positive proof for
        // the bounded grace period. It never promotes unproven or withdrawn
        // readiness. Confirmed dependency failures withdraw readiness at once.
        if (sample != DependencySample::Cancelled
            || now.duration_since(failure_started_at) >= failure_grace)
            && self.readiness == DependencyReadiness::Ready
        {
            self.readiness = DependencyReadiness::Withdrawn;
        }
        DependencyHealthObservation::Degraded {
            report_transition: self.consecutive_failures == 1 || (was_ready && !self.is_ready()),
            failures: self.consecutive_failures,
        }
    }
}

fn update_dependency_readiness(
    ready: &AtomicBool,
    temporal_health: &DependencyHealthTracker,
    hubu_health: &DependencyHealthTracker,
) {
    ready.store(
        temporal_health.is_ready() && hubu_health.is_ready(),
        Ordering::SeqCst,
    );
}

fn record_dependency_sample(
    tracker: &mut DependencyHealthTracker,
    dependency: DependencyName,
    sample: DependencySample,
    grpc_code: Option<&str>,
    now: Instant,
    failure_grace: Duration,
) {
    let observation = tracker.observe(sample, now, failure_grace);
    match observation {
        DependencyHealthObservation::Healthy
        | DependencyHealthObservation::Degraded {
            report_transition: false,
            ..
        } => {}
        DependencyHealthObservation::Degraded {
            report_transition: true,
            failures,
        } => {
            crate::lifecycle::log_dependency_probe(
                dependency,
                probe_outcome(sample),
                failures,
                grpc_code,
            );
        }
        DependencyHealthObservation::Recovered { failures } => {
            crate::lifecycle::log_dependency_probe(
                dependency,
                DependencyProbeOutcome::Recovered,
                failures,
                None,
            );
        }
    }
}

fn probe_outcome(sample: DependencySample) -> DependencyProbeOutcome {
    match sample {
        DependencySample::Healthy => DependencyProbeOutcome::Recovered,
        DependencySample::Unhealthy => DependencyProbeOutcome::Unhealthy,
        DependencySample::Cancelled | DependencySample::Indeterminate => {
            DependencyProbeOutcome::Indeterminate
        }
    }
}

async fn wait_for_shutdown<F, H>(
    shutdown: F,
    completion: futures::channel::oneshot::Receiver<()>,
    health: H,
    ready: Arc<AtomicBool>,
) -> LifecycleReason
where
    F: Future<Output = ()>,
    H: Future<Output = Infallible>,
{
    let worker_or_health = async {
        match select(Box::pin(completion), Box::pin(health)).await {
            Either::Left(_) => LifecycleReason::WorkerUnavailable,
            Either::Right((never, _)) => match never {},
        }
    };
    let reason = match select(Box::pin(shutdown), Box::pin(worker_or_health)).await {
        Either::Left(_) => LifecycleReason::OperatorSignal,
        Either::Right((reason, _)) => reason,
    };
    ready.store(false, Ordering::SeqCst);
    reason
}

async fn stop_worker(
    worker: StartedTemporalWorker,
    timeout: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    worker.shutdown();
    tokio::time::timeout(timeout, tokio::task::spawn_blocking(move || worker.join()))
        .await
        .map_err(|_| std::io::Error::other("Temporal worker drain timed out"))?
        .map_err(|_| std::io::Error::other("Temporal worker join task panicked"))??;
    Ok(())
}

async fn dispatch(State(state): State<ApplicationState>, request: Request<Body>) -> Response {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    if method == "GET" && path == "/livez" {
        return json_transport(StatusCode::OK, json!({"status":"live"}));
    }
    if method == "GET" && path == "/readyz" {
        if !state.hubu_ready.load(Ordering::SeqCst) {
            return json_transport(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"status":"not_ready", "reason_code":"hubu_unavailable"}),
            );
        }
        return readiness_response(&state.ready);
    }
    if method == "GET" && path == "/version" {
        return json_transport(
            StatusCode::OK,
            serde_json::to_value(gongbu_build_info::build_info())
                .unwrap_or_else(|_| json!({"status":"unavailable"})),
        );
    }
    if method == "POST" && path == "/v2/executions" && !state.ready.load(Ordering::SeqCst) {
        let schema_version = crate::http::SCHEMA_VERSION;
        if !state.hubu_ready.load(Ordering::SeqCst) {
            return into_axum(crate::http::ApiError::hubu_unavailable().response(schema_version));
        }
        return json_transport(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"schema_version":schema_version,"error":{"code":"not_ready","message":"execution admission is temporarily unavailable"}}),
        );
    }
    let admission_route = match (method.as_str(), path.as_str()) {
        ("POST", "/v2/executions") => Some(AdmissionRoute::CreateExecutionV2),
        _ => None,
    };
    let account = state.authenticator.authenticate(request.headers()).ok();
    let body = match to_bytes(request.into_body(), MAX_REQUEST_BYTES).await {
        Ok(body) => body,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    let api = state.api.clone();
    match tokio::task::spawn_blocking(move || {
        let response = api.handle(&method, &path, account.as_ref(), &body);
        if let Some(route) = admission_route {
            crate::lifecycle::log_admission_rejection(route, response.status, &response.body);
        }
        response
    })
    .await
    {
        Ok(response) => into_axum(response),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn readiness_response(ready: &AtomicBool) -> Response {
    let is_ready = ready.load(Ordering::SeqCst);
    json_transport(
        if is_ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        json!({"status": if is_ready { "ready" } else { "not_ready" }}),
    )
}

fn json_transport(status: StatusCode, body: serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&body).unwrap_or_default(),
    )
        .into_response()
}

fn into_axum(response: HttpResponse) -> Response {
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [(header::CONTENT_TYPE, response.content_type)],
        response.body,
    )
        .into_response()
}

pub fn listener_address(listener: &tokio::net::TcpListener) -> std::io::Result<SocketAddr> {
    listener.local_addr()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        provider::{contract::PricingCatalog, registry::ProviderRegistry},
        provider_targets::ProviderTargetConfig,
    };

    #[test]
    fn preserves_domain_http_response_at_transport_boundary() {
        let response = into_axum(HttpResponse {
            status: 409,
            content_type: "application/json".into(),
            body: br#"{"error":"conflict"}"#.to_vec(),
        });
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let body = runtime
            .block_on(to_bytes(response.into_body(), MAX_REQUEST_BYTES))
            .unwrap();
        assert_eq!(body, br#"{"error":"conflict"}"#.as_slice());
    }

    #[test]
    fn worker_completion_triggers_http_shutdown() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (completion_tx, completion_rx) = futures::channel::oneshot::channel();
        completion_tx.send(()).unwrap();
        let ready = Arc::new(AtomicBool::new(true));
        let reason = runtime.block_on(wait_for_shutdown(
            futures::future::pending(),
            completion_rx,
            futures::future::pending(),
            ready.clone(),
        ));
        assert_eq!(reason, LifecycleReason::WorkerUnavailable);
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[test]
    fn dependency_loss_does_not_complete_the_process_supervisor() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let (_completion_tx, completion_rx) = futures::channel::oneshot::channel();
            let ready = Arc::new(AtomicBool::new(true));
            let mut supervisor = Box::pin(wait_for_shutdown(
                async move {
                    let _ = shutdown_rx.await;
                },
                completion_rx,
                futures::future::pending::<Infallible>(),
                ready.clone(),
            ));

            ready.store(false, Ordering::SeqCst);
            assert!(futures::poll!(supervisor.as_mut()).is_pending());
            shutdown_tx.send(()).unwrap();
            assert_eq!(supervisor.await, LifecycleReason::OperatorSignal);
        });
    }

    #[test]
    fn initial_cancelled_probe_cannot_create_readiness() {
        let mut tracker = DependencyHealthTracker::unproven();
        let started = Instant::now();
        let grace = Duration::from_secs(30);
        assert_eq!(
            tracker.observe(DependencySample::Cancelled, started, grace),
            DependencyHealthObservation::Degraded {
                report_transition: true,
                failures: 1,
            }
        );
        assert!(!tracker.is_ready());
        assert_eq!(
            tracker.observe(
                DependencySample::Cancelled,
                started + Duration::from_secs(1),
                grace,
            ),
            DependencyHealthObservation::Degraded {
                report_transition: false,
                failures: 2,
            }
        );
        assert!(!tracker.is_ready());
        assert_eq!(
            tracker.observe(
                DependencySample::Healthy,
                started + Duration::from_secs(2),
                grace,
            ),
            DependencyHealthObservation::Healthy
        );
        assert!(tracker.is_ready());
        assert_eq!(tracker.failure_started_at, None);
        assert_eq!(tracker.consecutive_failures, 0);
    }

    #[test]
    fn temporal_transport_errors_distinguish_cancelled_from_unavailable() {
        assert_eq!(
            temporal_probe_sample(Ok(())),
            (DependencySample::Healthy, None)
        );
        assert_eq!(
            temporal_probe_sample(Err(temporalio_client::tonic::Status::cancelled(
                "connection rotation",
            ))),
            (DependencySample::Cancelled, Some("cancelled".into()))
        );
        assert_eq!(
            temporal_probe_sample(Err(temporalio_client::tonic::Status::unavailable(
                "dependency unavailable",
            ))),
            (DependencySample::Indeterminate, Some("unavailable".into()))
        );
    }

    #[test]
    fn positive_proof_survives_short_cancelled_sequence_and_recovers() {
        let mut tracker = DependencyHealthTracker::from_positive_proof();
        let started = Instant::now();
        let grace = Duration::from_secs(30);
        assert_eq!(
            tracker.observe(DependencySample::Cancelled, started, grace),
            DependencyHealthObservation::Degraded {
                report_transition: true,
                failures: 1,
            }
        );
        assert!(tracker.is_ready());
        assert_eq!(
            tracker.observe(
                DependencySample::Cancelled,
                started + Duration::from_secs(29),
                grace,
            ),
            DependencyHealthObservation::Degraded {
                report_transition: false,
                failures: 2,
            }
        );
        assert!(tracker.is_ready());
        assert_eq!(tracker.failure_started_at, Some(started));
        assert_eq!(tracker.consecutive_failures, 2);
        assert_eq!(
            tracker.observe(
                DependencySample::Healthy,
                started + Duration::from_millis(29_500),
                grace,
            ),
            DependencyHealthObservation::Recovered { failures: 2 }
        );
        assert!(tracker.is_ready());
        assert_eq!(tracker.failure_started_at, None);
        assert_eq!(tracker.consecutive_failures, 0);
    }

    #[test]
    fn sustained_cancelled_sequence_withdraws_readiness_at_grace_boundary() {
        let mut tracker = DependencyHealthTracker::from_positive_proof();
        let started = Instant::now();
        let grace = Duration::from_secs(30);
        assert!(matches!(
            tracker.observe(DependencySample::Cancelled, started, grace),
            DependencyHealthObservation::Degraded { failures: 1, .. }
        ));
        assert!(tracker.is_ready());
        assert!(matches!(
            tracker.observe(
                DependencySample::Cancelled,
                started + Duration::from_secs(29),
                grace,
            ),
            DependencyHealthObservation::Degraded { failures: 2, .. }
        ));
        assert!(tracker.is_ready());
        assert_eq!(
            tracker.observe(
                DependencySample::Cancelled,
                started + Duration::from_secs(30),
                grace,
            ),
            DependencyHealthObservation::Degraded {
                report_transition: true,
                failures: 3,
            }
        );
        assert!(!tracker.is_ready());
        assert_eq!(
            tracker.observe(
                DependencySample::Cancelled,
                started + Duration::from_secs(31),
                grace,
            ),
            DependencyHealthObservation::Degraded {
                report_transition: false,
                failures: 4,
            }
        );
    }

    #[test]
    fn confirmed_dependency_failure_withdraws_readiness_immediately() {
        let started = Instant::now();
        let grace = Duration::from_secs(30);
        for sample in [DependencySample::Unhealthy, DependencySample::Indeterminate] {
            let mut tracker = DependencyHealthTracker::from_positive_proof();
            assert_eq!(
                tracker.observe(sample, started, grace),
                DependencyHealthObservation::Degraded {
                    report_transition: true,
                    failures: 1,
                }
            );
            assert!(!tracker.is_ready());
            assert_eq!(tracker.failure_started_at, Some(started));
        }
    }

    #[test]
    fn sustained_temporal_failure_stays_withdrawn_until_recovery() {
        let mut tracker = DependencyHealthTracker::from_positive_proof();
        let started = Instant::now();
        let grace = Duration::from_secs(30);
        for (offset, failures) in [(0, 1), (30, 2), (60, 3)] {
            assert_eq!(
                tracker.observe(
                    temporal_probe_sample(Err(temporalio_client::tonic::Status::unavailable(
                        "dependency unavailable",
                    )))
                    .0,
                    started + Duration::from_secs(offset),
                    grace,
                ),
                DependencyHealthObservation::Degraded {
                    report_transition: failures == 1,
                    failures,
                }
            );
            assert!(!tracker.is_ready());
        }
        assert_eq!(
            tracker.observe(
                DependencySample::Healthy,
                started + Duration::from_secs(61),
                grace,
            ),
            DependencyHealthObservation::Recovered { failures: 3 }
        );
        assert!(tracker.is_ready());
    }

    #[test]
    fn mixed_failure_samples_never_reset_or_restore_the_grace_window() {
        let mut tracker = DependencyHealthTracker::from_positive_proof();
        let started = Instant::now();
        let grace = Duration::from_secs(30);
        tracker.observe(DependencySample::Cancelled, started, grace);
        assert!(tracker.is_ready());
        assert_eq!(
            tracker.observe(
                DependencySample::Indeterminate,
                started + Duration::from_secs(5),
                grace,
            ),
            DependencyHealthObservation::Degraded {
                report_transition: true,
                failures: 2,
            }
        );
        assert!(!tracker.is_ready());
        assert_eq!(tracker.failure_started_at, Some(started));
        assert_eq!(
            tracker.observe(
                DependencySample::Cancelled,
                started + Duration::from_secs(29),
                grace,
            ),
            DependencyHealthObservation::Degraded {
                report_transition: false,
                failures: 3,
            }
        );
        assert!(!tracker.is_ready());
        assert_eq!(
            tracker.observe(
                DependencySample::Unhealthy,
                started + Duration::from_secs(30),
                grace,
            ),
            DependencyHealthObservation::Degraded {
                report_transition: false,
                failures: 4,
            }
        );
        assert!(!tracker.is_ready());
    }

    #[test]
    fn probe_interval_never_exceeds_failure_grace() {
        assert_eq!(
            dependency_probe_interval(Duration::from_secs(300), Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        assert_eq!(
            dependency_probe_interval(Duration::from_secs(5), Duration::from_secs(30)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn dependency_readiness_composes_cancelled_grace_with_fail_closed_hubu() {
        let ready = AtomicBool::new(true);
        let started = Instant::now();
        let grace = Duration::from_secs(30);
        let mut temporal_health = DependencyHealthTracker::from_positive_proof();
        let mut hubu_health = DependencyHealthTracker::from_positive_proof();

        temporal_health.observe(DependencySample::Cancelled, started, grace);
        update_dependency_readiness(&ready, &temporal_health, &hubu_health);
        assert!(ready.load(Ordering::SeqCst));

        hubu_health.observe(DependencySample::Unhealthy, started, grace);
        update_dependency_readiness(&ready, &temporal_health, &hubu_health);
        assert!(!ready.load(Ordering::SeqCst));

        hubu_health.observe(DependencySample::Healthy, started, grace);
        update_dependency_readiness(&ready, &temporal_health, &hubu_health);
        assert!(ready.load(Ordering::SeqCst));

        temporal_health.observe(
            DependencySample::Indeterminate,
            started + Duration::from_secs(1),
            grace,
        );
        update_dependency_readiness(&ready, &temporal_health, &hubu_health);
        assert!(!ready.load(Ordering::SeqCst));

        temporal_health.observe(
            DependencySample::Healthy,
            started + Duration::from_secs(2),
            grace,
        );
        update_dependency_readiness(&ready, &temporal_health, &hubu_health);
        assert!(ready.load(Ordering::SeqCst));
    }

    #[test]
    fn operator_signal_removes_readiness_and_reports_shutdown_reason() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_completion_tx, completion_rx) = futures::channel::oneshot::channel();
        let ready = Arc::new(AtomicBool::new(true));
        let reason = runtime.block_on(wait_for_shutdown(
            futures::future::ready(()),
            completion_rx,
            futures::future::pending(),
            ready.clone(),
        ));
        assert_eq!(reason, LifecycleReason::OperatorSignal);
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[test]
    fn repeated_execution_failures_leave_readiness_and_supervisor_healthy() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let (_completion_tx, completion_rx) = futures::channel::oneshot::channel();
            let ready = Arc::new(AtomicBool::new(true));
            let mut supervisor = Box::pin(wait_for_shutdown(
                async move {
                    let _ = shutdown_rx.await;
                },
                completion_rx,
                futures::future::pending(),
                ready.clone(),
            ));

            for _ in 0..64 {
                crate::lifecycle::log(LifecycleReason::ExecutionFailure);
                assert_eq!(readiness_response(&ready).status(), StatusCode::OK);
                assert!(futures::poll!(supervisor.as_mut()).is_pending());
            }
            assert!(ready.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn verified_gemini_pack_runs_through_durable_workflow_artifacts_and_settlement() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::{
                http_kernel::{ArtifactDownloadPolicy, InvocationDeadline},
                pack::{Archetype, ArtifactFetchError},
                pack_sync::{SyncFixedEngine, SyncTransport, TransportFailure, TransportResponse},
                verified_packs::verified_packs,
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use base64::{engine::general_purpose::STANDARD, Engine};
        use image::{DynamicImage, ImageFormat, RgbaImage};
        use serde_json::json;
        use std::{
            collections::BTreeMap,
            io::Cursor,
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };
        use tempfile::tempdir;

        struct FixtureSecrets;
        impl SecretProvider for FixtureSecrets {
            fn resolve(&self, _: &SecretReference) -> Result<ProviderSecret, SecretError> {
                Ok(crate::secrets::secret_for_test("fixture-secret"))
            }
        }
        struct FixtureTransport(AtomicUsize, Vec<u8>);
        impl SyncTransport for FixtureTransport {
            fn post_json(
                &self,
                endpoint: &reqwest::Url,
                auth: (&str, &str),
                _: &BTreeMap<String, String>,
                body: &serde_json::Value,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                assert_eq!(
                    endpoint.as_str(),
                    "https://generativelanguage.googleapis.com/v1beta/interactions"
                );
                assert_eq!(auth, ("x-goog-api-key", "fixture-secret"));
                assert_eq!(
                    body,
                    &json!({"model": "gemini-3.1-flash-lite-image",
                        "input": [{"type": "text", "text": "draw a cat"}],
                        "response_format": {"type": "image", "image_size": "1K"}})
                );
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(TransportResponse {
                    status: 200,
                    headers: BTreeMap::from([(
                        "x-goog-request-id".into(),
                        "google-request-1".into(),
                    )]),
                    body: json!({"id":"interaction-1","status":"completed","steps":[{"type":"model_output","content":[{"type":"image","mime_type":"image/png","data":STANDARD.encode(&self.1)}]}],"usage":{"input_tokens":3,"output_tokens":7}}),
                })
            }
            fn download(
                &self,
                _: &reqwest::Url,
                _: &ArtifactDownloadPolicy,
                _: InvocationDeadline,
            ) -> Result<Vec<u8>, ArtifactFetchError> {
                unreachable!("Gemini images are inline")
            }
        }
        #[derive(Default)]
        struct FixtureHubu {
            claims: AtomicUsize,
            settlements: AtomicUsize,
        }
        impl HubuActivities for FixtureHubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                self.claims.fetch_add(1, Ordering::SeqCst);
                Ok("claim".into())
            }
            fn validate_claim(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                units: i64,
            ) -> Result<String, WorkflowActivityError> {
                // 3.36¢ for one 1k Flash-Lite image, exactly.
                assert_eq!(units, 33_600);
                self.settlements.fetch_add(1, Ordering::SeqCst);
                Ok("hubu-settlement-1".into())
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                unreachable!("happy path does not release")
            }
        }

        let mut png = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255])))
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let calls = Arc::new(FixtureTransport(AtomicUsize::new(0), png.clone()));
        let pack = verified_packs()
            .into_iter()
            .find(|pack| pack.pack_id() == "google-gemini-developer-image")
            .unwrap();
        let secret = SecretReference::new("gongbu.google", "fixture").unwrap();
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 2,
            "provider_configs": pack.provider_configs(&secret),
        }))
        .unwrap();
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "catalog_version": "gemini-pack-test",
                "rules": pack.pricing_rules(),
            }))
            .unwrap(),
        )
        .unwrap();
        let model = pack.model("gemini-3.1-flash-lite-image").unwrap();
        let target = targets
            .resolve_active(&pack.target_key(model))
            .unwrap()
            .clone();
        let input = json!({"prompt":"draw a cat","image_count":1,"image_size":"1k"});
        let request = pack.prepare(&model.model, &input).unwrap().request;
        let snapshot = pricing
            .snapshot_for_target(&target.target_key(), &request)
            .unwrap();
        let repository = Repository::in_memory().unwrap();
        let params = CreateExecutionParams {
            account_id: "account".into(),
            operation_key: "gemini-workflow".into(),
            hubu_authorization_id: "token-ref".into(),
            hubu_claim_id: None,
            hubu_token_reference: HubuTokenReference::new("token-ref").unwrap(),
            authorized_units: snapshot.estimated_units,
            authorization_currency: "USD".into(),
            normalized_input: input,
            input_hash: "hash".into(),
            input_schema_version: 1,
            target: target.target_key().canonical_name(),
            config_version: target.provider_config_version.clone(),
            workload_type: target.workload_type.clone(),
            provider: target.provider.clone(),
            adapter: target.adapter.clone(),
            model: target.model.clone(),
            provider_config_version: target.provider_config_version.clone(),
            provider_config_digest: target.digest().to_owned(),
            pricing_snapshot: serde_json::to_value(&snapshot).unwrap(),
            pricing_schema_version: i64::from(snapshot.schema_version),
            execution_scope: None,
            created_at: "now".into(),
        };
        let mut mismatched = params.clone();
        mismatched.operation_key = "gemini-digest-mismatch".into();
        mismatched.provider_config_digest = format!("sha256:{}", "b".repeat(64));
        let execution = repository.create_execution(&params).unwrap();
        let mismatched = repository.create_execution(&mismatched).unwrap();
        let invalid = [
            (
                "gemini-invalid-prompt",
                json!({"prompt":"   ","image_count":1,"image_size":"1k"}),
            ),
            (
                "gemini-invalid-options",
                json!({"prompt":"cat","image_count":1,"image_size":"1k","options":{"seed":1}}),
            ),
        ]
        .map(|(operation_key, normalized_input)| {
            let mut invalid = params.clone();
            invalid.operation_key = operation_key.into();
            invalid.normalized_input = normalized_input;
            repository.create_execution(&invalid).unwrap()
        });
        let root = tempdir().unwrap();
        let artifact_service = ArtifactService::new(
            repository.clone(),
            LocalFsStorage::new(root.path()),
            ArtifactLimits::default(),
        );
        let hubu = Arc::new(FixtureHubu::default());
        let mut registry = ProviderRegistry::new();
        registry.register_pack(pack.clone());
        let fixture_calls = calls.clone();
        registry.register_pack_engine(Archetype::SyncFixed, move |target, pack| {
            Ok(Arc::new(SyncFixedEngine::new(
                pack.clone(),
                &target.model,
                fixture_calls.clone(),
                ArtifactLimits::default().max_encoded_bytes,
            )?))
        });
        let providers = ValidatedProviderCatalog::bind(targets, pricing, &registry).unwrap();
        let runner = PersistedExecutionRunner::new(
            repository.clone(),
            hubu.clone(),
            Arc::new(GenericProviderActivities::new(
                repository.clone(),
                providers,
                Arc::new(FixtureSecrets),
                hubu.clone(),
            )),
            Arc::new(ArtifactServiceActivities::new(
                artifact_service.clone(),
                || "now".into(),
            )),
            || "now".into(),
        );
        assert_eq!(
            runner.run_execution(&execution.execution_id).unwrap(),
            "succeeded"
        );
        assert_eq!(calls.0.load(Ordering::SeqCst), 1);
        assert_eq!(hubu.claims.load(Ordering::SeqCst), 1);
        assert_eq!(hubu.settlements.load(Ordering::SeqCst), 1);
        let attempt = repository
            .get_provider_attempt_for_execution(&execution.execution_id)
            .unwrap();
        assert_eq!(
            attempt.provider_request_id.as_deref(),
            Some("google-request-1")
        );
        assert_eq!(attempt.provider_operation_id, None);
        let artifacts = artifact_service
            .list_for_account(&execution.execution_id, "account")
            .unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(
            artifact_service
                .retrieve_for_account(&artifacts[0].artifact_id, "account")
                .unwrap()
                .bytes,
            png
        );
        assert_eq!(
            repository
                .get_receipt_for_execution(&execution.execution_id)
                .unwrap()
                .settlement_units,
            33_600
        );
        assert_eq!(
            runner.run_execution(&mismatched.execution_id).unwrap(),
            "failed"
        );
        assert_eq!(hubu.claims.load(Ordering::SeqCst), 1);
        assert_eq!(calls.0.load(Ordering::SeqCst), 1);
        for invalid in invalid {
            assert_eq!(
                runner.run_execution(&invalid.execution_id).unwrap(),
                "failed"
            );
            assert!(repository
                .get_provider_attempt_for_execution(&invalid.execution_id)
                .is_err());
        }
        assert_eq!(hubu.claims.load(Ordering::SeqCst), 1);
        assert_eq!(calls.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_draft_is_edited_by_artifact_id_and_both_settle_through_the_durable_workflow() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::{
                http_kernel::{ArtifactDownloadPolicy, InvocationDeadline},
                pack::{Archetype, ArtifactFetchError, Pack},
                pack_sync::{SyncFixedEngine, SyncTransport, TransportFailure, TransportResponse},
                verified_packs::verified_packs,
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use base64::{engine::general_purpose::STANDARD, Engine};
        use image::{DynamicImage, ImageFormat, RgbaImage};
        use serde_json::json;
        use std::{
            collections::BTreeMap,
            io::Cursor,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Mutex,
            },
            time::Duration,
        };
        use tempfile::tempdir;

        fn png(rgba: [u8; 4]) -> Vec<u8> {
            let mut png = Vec::new();
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, image::Rgba(rgba)))
                .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
                .unwrap();
            png
        }
        struct FixtureSecrets;
        impl SecretProvider for FixtureSecrets {
            fn resolve(&self, _: &SecretReference) -> Result<ProviderSecret, SecretError> {
                Ok(crate::secrets::secret_for_test("fixture-secret"))
            }
        }
        /// Returns the draft for a prompt alone, and the edit when the
        /// request carries the draft's bytes as its input image.
        struct FixtureTransport {
            calls: AtomicUsize,
            draft: Vec<u8>,
            edited: Vec<u8>,
        }
        impl SyncTransport for FixtureTransport {
            fn post_json(
                &self,
                _: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                body: &serde_json::Value,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                let input = body["input"].as_array().unwrap();
                let image = if input.len() == 1 {
                    assert_eq!(input[0], json!({"type": "text", "text": "draw a cat"}));
                    &self.draft
                } else {
                    assert_eq!(
                        input,
                        &[
                            json!({"type": "text", "text": "make it blue"}),
                            json!({"type": "image", "mime_type": "image/png",
                                "data": STANDARD.encode(&self.draft)}),
                        ]
                    );
                    &self.edited
                };
                Ok(TransportResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: json!({"id":format!("interaction-{call}"),"status":"completed","steps":[{"type":"model_output","content":[{"type":"image","mime_type":"image/png","data":STANDARD.encode(image)}]}]}),
                })
            }
            fn download(
                &self,
                _: &reqwest::Url,
                _: &ArtifactDownloadPolicy,
                _: InvocationDeadline,
            ) -> Result<Vec<u8>, ArtifactFetchError> {
                unreachable!("Gemini images are inline")
            }
        }
        #[derive(Default)]
        struct LedgerHubu {
            claims: AtomicUsize,
            settled: Mutex<Vec<i64>>,
        }
        impl HubuActivities for LedgerHubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                self.claims.fetch_add(1, Ordering::SeqCst);
                Ok("claim".into())
            }
            fn validate_claim(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                units: i64,
            ) -> Result<String, WorkflowActivityError> {
                let mut settled = self.settled.lock().unwrap();
                settled.push(units);
                Ok(format!("settlement-{}", settled.len()))
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
        }

        let transport = Arc::new(FixtureTransport {
            calls: AtomicUsize::new(0),
            draft: png([1, 2, 3, 255]),
            edited: png([0, 0, 255, 255]),
        });
        // The v1 packs: one revision per target.
        let packs: Vec<Pack> = verified_packs()
            .into_iter()
            .filter(|pack| pack.provider() == "google" && !pack.has_size_presets())
            .collect();
        let secret = SecretReference::new("gongbu.google", "fixture").unwrap();
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 2,
            "provider_configs": packs
                .iter()
                .flat_map(|pack| pack.provider_configs(&secret))
                .collect::<Vec<_>>(),
        }))
        .unwrap();
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "catalog_version": "gemini-edit-test",
                "rules": packs.iter().flat_map(Pack::pricing_rules).collect::<Vec<_>>(),
            }))
            .unwrap(),
        )
        .unwrap();
        let repository = Repository::in_memory().unwrap();
        let create = |workload: &str, account: &str, key: &str, input: serde_json::Value| {
            let pack = packs
                .iter()
                .find(|pack| pack.workload_type() == workload)
                .unwrap();
            let model = pack.model("gemini-3.1-flash-image").unwrap();
            let target = targets.resolve_active(&pack.target_key(model)).unwrap();
            let request = pack.prepare(&model.model, &input).unwrap().request;
            let snapshot = pricing
                .snapshot_for_target(&target.target_key(), &request)
                .unwrap();
            repository
                .create_execution(&CreateExecutionParams {
                    account_id: account.into(),
                    operation_key: key.into(),
                    hubu_authorization_id: key.into(),
                    hubu_claim_id: None,
                    hubu_token_reference: HubuTokenReference::new(key).unwrap(),
                    authorized_units: snapshot.estimated_units,
                    authorization_currency: "USD".into(),
                    normalized_input: input,
                    input_hash: "hash".into(),
                    input_schema_version: 1,
                    target: target.target_key().canonical_name(),
                    config_version: target.provider_config_version.clone(),
                    workload_type: target.workload_type.clone(),
                    provider: target.provider.clone(),
                    adapter: target.adapter.clone(),
                    model: target.model.clone(),
                    provider_config_version: target.provider_config_version.clone(),
                    provider_config_digest: target.digest().to_owned(),
                    pricing_snapshot: serde_json::to_value(&snapshot).unwrap(),
                    pricing_schema_version: i64::from(snapshot.schema_version),
                    execution_scope: None,
                    created_at: "now".into(),
                })
                .unwrap()
        };
        let root = tempdir().unwrap();
        let artifact_service = ArtifactService::new(
            repository.clone(),
            LocalFsStorage::new(root.path()),
            ArtifactLimits::default(),
        );
        let hubu = Arc::new(LedgerHubu::default());
        // The operator's reference folder, holding the mascot.
        let references = tempdir().unwrap();
        let mascot = png([9, 9, 9, 255]);
        std::fs::write(references.path().join("hubu mascot.png"), &mascot).unwrap();
        let mut registry = ProviderRegistry::new();
        for pack in &packs {
            registry.register_pack(pack.clone());
        }
        let engine_transport = transport.clone();
        registry.register_pack_engine(Archetype::SyncFixed, move |target, pack| {
            Ok(Arc::new(SyncFixedEngine::new(
                pack.clone(),
                &target.model,
                engine_transport.clone(),
                ArtifactLimits::default().max_encoded_bytes,
            )?))
        });
        let providers =
            ValidatedProviderCatalog::bind(targets.clone(), pricing.clone(), &registry).unwrap();
        let runner = PersistedExecutionRunner::new(
            repository.clone(),
            hubu.clone(),
            Arc::new(
                GenericProviderActivities::new(
                    repository.clone(),
                    providers,
                    Arc::new(FixtureSecrets),
                    hubu.clone(),
                )
                .with_input_artifacts(artifact_service.clone())
                .with_reference_images(Some(
                    crate::reference::ReferenceLibrary::open(
                        references.path(),
                        ArtifactLimits::default(),
                    )
                    .unwrap(),
                )),
            ),
            Arc::new(ArtifactServiceActivities::new(
                artifact_service.clone(),
                || "now".into(),
            )),
            || "now".into(),
        );

        let draft = create(
            "image_generation",
            "account",
            "draft",
            json!({"prompt": "draw a cat", "image_size": "1k"}),
        );
        assert_eq!(
            runner.run_execution(&draft.execution_id).unwrap(),
            "succeeded"
        );
        let draft_artifact = artifact_service
            .list_for_account(&draft.execution_id, "account")
            .unwrap()
            .remove(0);

        let edit_input = json!({
            "prompt": "make it blue",
            "image_size": "1k",
            "input_images": [draft_artifact.artifact_id],
        });
        // Another account can't name this account's draft.
        let foreign = create("image_edit", "intruder", "foreign-edit", edit_input.clone());
        assert_eq!(
            runner.run_execution(&foreign.execution_id).unwrap(),
            "failed"
        );
        assert!(repository
            .get_provider_attempt_for_execution(&foreign.execution_id)
            .is_err());
        assert_eq!(hubu.claims.load(Ordering::SeqCst), 1);

        let edit = create("image_edit", "account", "edit", edit_input);
        assert_eq!(
            runner.run_execution(&edit.execution_id).unwrap(),
            "succeeded"
        );
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        let edited = artifact_service
            .list_for_account(&edit.execution_id, "account")
            .unwrap();
        assert_eq!(
            artifact_service
                .retrieve_for_account(&edited[0].artifact_id, "account")
                .unwrap()
                .bytes,
            transport.edited
        );
        // 6.7¢ for the draft; 6.7¢ plus 0.056¢ for the one input image.
        assert_eq!(*hubu.settled.lock().unwrap(), [67_000, 67_560]);

        // A reference image approved at one digest is never sent once its
        // file changes: the edit releases before the provider is called.
        let digest = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&mascot));
        let changed = create(
            "image_edit",
            "account",
            "changed-reference",
            json!({
                "prompt": "make it blue",
                "image_size": "1k",
                "input_images": [format!("reference:hubu mascot.png@sha256:{digest}")],
            }),
        );
        std::fs::write(
            references.path().join("hubu mascot.png"),
            png([0, 0, 0, 255]),
        )
        .unwrap();
        assert_eq!(
            runner.run_execution(&changed.execution_id).unwrap(),
            "failed"
        );
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        assert_eq!(hubu.claims.load(Ordering::SeqCst), 2);
        for (execution, units) in [(&draft, 67_000), (&edit, 67_560)] {
            assert_eq!(
                repository
                    .get_receipt_for_execution(&execution.execution_id)
                    .unwrap()
                    .settlement_units,
                units
            );
        }
    }

    #[test]
    fn flux_workflow_settles_delivered_edits_and_releases_rejected_submissions() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::{
                http_kernel::{ArtifactDownloadPolicy, InvocationDeadline},
                pack::{Archetype, ArtifactFetchError, Pack},
                pack_async::AsyncPollEngine,
                pack_sync::{SyncTransport, TransportFailure, TransportResponse},
                verified_packs::verified_packs,
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use base64::{engine::general_purpose::STANDARD, Engine};
        use image::{DynamicImage, ImageFormat, RgbaImage};
        use serde_json::json;
        use std::{
            collections::BTreeMap,
            io::Cursor,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Mutex,
            },
            time::Duration,
        };
        use tempfile::tempdir;

        fn png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
            let mut png = Vec::new();
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(width, height, image::Rgba(rgba)))
                .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
                .unwrap();
            png
        }
        struct FixtureSecrets;
        impl SecretProvider for FixtureSecrets {
            fn resolve(&self, _: &SecretReference) -> Result<ProviderSecret, SecretError> {
                Ok(crate::secrets::secret_for_test("fixture-secret"))
            }
        }
        /// Accepts each submission as its own job. The draft is a prompt
        /// alone; the edit must carry the draft's bytes as input_image. Each
        /// job reports BFL's credits for what it billed.
        struct FixtureTransport {
            bodies: Mutex<Vec<serde_json::Value>>,
            polls: AtomicUsize,
            draft: Vec<u8>,
            edited: Vec<u8>,
            rejection: Mutex<Option<TransportResponse>>,
        }
        impl SyncTransport for FixtureTransport {
            fn post_json(
                &self,
                url: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                body: &serde_json::Value,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                assert_eq!(url.as_str(), "https://api.bfl.ai/v1/flux-2-pro");
                let mut bodies = self.bodies.lock().unwrap();
                bodies.push(body.clone());
                if let Some(rejection) = self.rejection.lock().unwrap().take() {
                    return Ok(rejection);
                }
                let job = format!("job-{}", bodies.len());
                Ok(TransportResponse {
                    status: 200,
                    headers: BTreeMap::from([("x-request-id".into(), format!("req-{job}"))]),
                    body: json!({"id": job,
                        "polling_url": format!("https://api.us1.bfl.ai/v1/get_result?id={job}")}),
                })
            }
            fn get_json(
                &self,
                url: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                self.polls.fetch_add(1, Ordering::SeqCst);
                let edit = url.as_str().ends_with("job-2");
                Ok(TransportResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: json!({"id": if edit { "job-2" } else { "job-1" }, "status": "Ready",
                    // 3 credits for the 1 MP output, plus 1.5 for the
                    // edit's 1 MP input image.
                    "cost": if edit { 4.5 } else { 3.0 },
                    "result": {"sample": if edit {
                        "https://delivery.us1.bfl.ai/edit.png"
                    } else {
                        "https://delivery.us1.bfl.ai/draft.png"
                    }}}),
                })
            }
            fn download(
                &self,
                url: &reqwest::Url,
                policy: &ArtifactDownloadPolicy,
                _: InvocationDeadline,
            ) -> Result<Vec<u8>, ArtifactFetchError> {
                policy
                    .validate_url(url)
                    .map_err(|_| ArtifactFetchError::Failed)?;
                Ok(if url.path() == "/edit.png" {
                    self.edited.clone()
                } else {
                    self.draft.clone()
                })
            }
        }
        #[derive(Default)]
        struct LedgerHubu {
            claims: AtomicUsize,
            settled: Mutex<Vec<i64>>,
            releases: AtomicUsize,
        }
        impl HubuActivities for LedgerHubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                self.claims.fetch_add(1, Ordering::SeqCst);
                Ok("claim".into())
            }
            fn validate_claim(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                units: i64,
            ) -> Result<String, WorkflowActivityError> {
                let mut settled = self.settled.lock().unwrap();
                settled.push(units);
                Ok(format!("settlement-{}", settled.len()))
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                self.releases.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let transport = Arc::new(FixtureTransport {
            bodies: Mutex::default(),
            rejection: Mutex::default(),
            polls: AtomicUsize::new(0),
            draft: png(1024, 1024, [1, 2, 3, 255]),
            edited: png(1024, 1024, [0, 0, 255, 255]),
        });
        // FLUX.2 [pro] v2 text-to-image and its edit target.
        let packs: Vec<Pack> = verified_packs()
            .into_iter()
            .filter(|pack| {
                (pack.pack_id() == "bfl-flux-2" && pack.has_size_presets())
                    || pack.pack_id() == "bfl-flux-2-edit"
            })
            .collect();
        assert_eq!(packs.len(), 2);
        let secret = SecretReference::new("gongbu.flux", "fixture").unwrap();
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 2,
            "provider_configs": packs
                .iter()
                .flat_map(|pack| pack.provider_configs(&secret))
                .collect::<Vec<_>>(),
        }))
        .unwrap();
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "catalog_version": "flux-edit-test",
                "rules": packs.iter().flat_map(Pack::pricing_rules).collect::<Vec<_>>(),
            }))
            .unwrap(),
        )
        .unwrap();
        let root = tempdir().unwrap();
        let database = root.path().join("gongbu.sqlite3");
        let redactor = || crate::redaction::Redactor::new([b"req-910".as_slice()]);
        let repository = Repository::open(&database, redactor()).unwrap();
        let create = |workload: &str, account: &str, key: &str, input: serde_json::Value| {
            let pack = packs
                .iter()
                .find(|pack| pack.workload_type() == workload)
                .unwrap();
            let model = pack.model("flux-2-pro").unwrap();
            let target = targets.resolve_active(&pack.target_key(model)).unwrap();
            let request = pack.prepare(&model.model, &input).unwrap().request;
            let snapshot = pricing
                .snapshot_for_target(&target.target_key(), &request)
                .unwrap();
            repository
                .create_execution(&CreateExecutionParams {
                    account_id: account.into(),
                    operation_key: key.into(),
                    hubu_authorization_id: key.into(),
                    hubu_claim_id: None,
                    hubu_token_reference: HubuTokenReference::new(key).unwrap(),
                    authorized_units: snapshot.estimated_units,
                    authorization_currency: "USD".into(),
                    normalized_input: input,
                    input_hash: "hash".into(),
                    input_schema_version: 1,
                    target: target.target_key().canonical_name(),
                    config_version: target.provider_config_version.clone(),
                    workload_type: target.workload_type.clone(),
                    provider: target.provider.clone(),
                    adapter: target.adapter.clone(),
                    model: target.model.clone(),
                    provider_config_version: target.provider_config_version.clone(),
                    provider_config_digest: target.digest().to_owned(),
                    pricing_snapshot: serde_json::to_value(&snapshot).unwrap(),
                    pricing_schema_version: i64::from(snapshot.schema_version),
                    execution_scope: None,
                    created_at: "now".into(),
                })
                .unwrap()
        };
        let artifact_service = ArtifactService::new(
            repository.clone(),
            LocalFsStorage::new(root.path()),
            ArtifactLimits::default(),
        );
        let hubu = Arc::new(LedgerHubu::default());
        let mut registry = ProviderRegistry::new();
        for pack in &packs {
            registry.register_pack(pack.clone());
        }
        let engine_transport = transport.clone();
        registry.register_pack_engine(Archetype::AsyncPoll, move |target, pack| {
            Ok(Arc::new(
                AsyncPollEngine::new(
                    pack.clone(),
                    &target.model,
                    engine_transport.clone(),
                    ArtifactLimits::default().max_encoded_bytes,
                )?
                .with_poll_interval_for_tests(Duration::from_millis(1)),
            ))
        });
        let providers =
            ValidatedProviderCatalog::bind(targets.clone(), pricing.clone(), &registry).unwrap();
        let runner = provider_execution_runner(
            repository.clone(),
            hubu.clone(),
            artifact_service.clone(),
            providers,
            Arc::new(FixtureSecrets),
            || "now".into(),
        );

        let draft = create(
            "image_generation",
            "account",
            "draft",
            json!({"prompt": "draw a cat", "image_size": "1k", "aspect_ratio": "1:1"}),
        );
        assert_eq!(
            runner.run_execution(&draft.execution_id, None).unwrap(),
            "succeeded"
        );
        let draft_artifact = artifact_service
            .list_for_account(&draft.execution_id, "account")
            .unwrap()
            .remove(0);

        let edit_input = json!({
            "prompt": "make it blue",
            "image_size": "1k",
            "aspect_ratio": "1:1",
            "input_images": [draft_artifact.artifact_id],
        });
        // Another account can't name this account's draft.
        let foreign = create("image_edit", "intruder", "foreign-edit", edit_input.clone());
        assert_eq!(
            runner.run_execution(&foreign.execution_id, None).unwrap(),
            "failed"
        );
        assert_eq!(transport.bodies.lock().unwrap().len(), 1);
        assert_eq!(hubu.claims.load(Ordering::SeqCst), 1);

        let edit = create("image_edit", "account", "edit", edit_input);
        for _ in 0..2 {
            assert_eq!(
                runner.run_execution(&edit.execution_id, None).unwrap(),
                "succeeded"
            );
        }
        // One submission each, however often the edit is replayed; the edit
        // sends the draft's verified bytes as BFL's input_image.
        let bodies = transport.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].get("input_image").is_none());
        assert_eq!(
            bodies[1]["input_image"],
            json!(STANDARD.encode(&transport.draft))
        );
        assert_eq!(transport.polls.load(Ordering::SeqCst), 2);
        let edited = artifact_service
            .list_for_account(&edit.execution_id, "account")
            .unwrap();
        assert_eq!(
            artifact_service
                .retrieve_for_account(&edited[0].artifact_id, "account")
                .unwrap()
                .bytes,
            transport.edited
        );
        // The edit held 3¢ + 4 × 1.5¢ and settled BFL's 4.5 credits.
        let hold: crate::provider::contract::PricingSnapshot =
            serde_json::from_value(edit.pricing_snapshot.clone()).unwrap();
        assert_eq!(hold.estimated_units, 90_000);
        assert_eq!(*hubu.settled.lock().unwrap(), [30_000, 45_000]);
        for (execution, units) in [(&draft, 30_000), (&edit, 45_000)] {
            assert_eq!(
                repository
                    .get_receipt_for_execution(&execution.execution_id)
                    .unwrap()
                    .settlement_units,
                units
            );
        }

        let validation = json!({"detail": [{"type":"too_short", "loc":["body","images",0],
            "msg":"private-prompt-canary", "input":"base64-image-canary",
            "ctx":{"url":"https://private.invalid/?signature=signed-url-canary"}}]});
        let cases = [
            (
                422,
                validation,
                Some("bfl-req-91"),
                Some("bfl-req-91"),
                "phase=submission http_status=422 provider_type=too_short provider_field=images",
            ),
            (
                413,
                json!(null),
                None,
                None,
                "phase=submission http_status=413",
            ),
            (
                429,
                json!({"detail":[{"type":"credential-canary","loc":["body","private-prompt-canary"]}]}),
                Some("https://private.invalid/?signature=signed-url-canary"),
                None,
                "phase=submission http_status=429",
            ),
            // A syntactically valid ID can still be a registered service credential.
            (
                400,
                json!({"request_id":"req-910"}),
                None,
                None,
                "phase=submission http_status=400",
            ),
        ];
        let mut rejected = Vec::new();
        for (status, body, header_id, expected_id, diagnostic) in cases {
            let key = format!("rejection-{status}");
            *transport.rejection.lock().unwrap() = Some(TransportResponse {
                status,
                body,
                headers: header_id
                    .into_iter()
                    .map(|id| ("x-bfl-request-id".into(), id.into()))
                    .collect(),
            });
            let execution = create(
                "image_generation",
                "account",
                &key,
                json!({"prompt":"draw a cat", "image_size":"1k", "aspect_ratio":"1:1"}),
            );
            for _ in 0..2 {
                assert_eq!(
                    runner.run_execution(&execution.execution_id, None).unwrap(),
                    "released"
                );
            }
            rejected.push((execution.execution_id, expected_id, diagnostic));
        }
        assert_eq!(transport.bodies.lock().unwrap().len(), 6);
        assert_eq!(transport.polls.load(Ordering::SeqCst), 2);
        assert_eq!(hubu.releases.load(Ordering::SeqCst), 4);
        assert_eq!(*hubu.settled.lock().unwrap(), [30_000, 45_000]);

        drop(runner);
        drop(artifact_service);
        drop(repository);
        let reopened = Repository::open(&database, redactor()).unwrap();
        for (id, request_id, diagnostic) in rejected {
            let attempt = reopened.get_provider_attempt_for_execution(&id).unwrap();
            assert_eq!(attempt.provider, "flux");
            assert_eq!(attempt.outcome, "failed");
            assert_eq!(
                attempt.failure_message_redacted.as_deref(),
                Some(diagnostic)
            );
            assert_eq!(attempt.provider_request_id.as_deref(), request_id);
            assert!(attempt.provider_operation_id.is_none());
            assert_eq!(attempt.provider_poll_count, 0);
            assert!(matches!(
                reopened.get_receipt_for_execution(&id),
                Err(crate::execution::Error::NotFound)
            ));
        }
        // Scan the closed fixture database for raw echo values, including
        // fields which must be discarded even when another detail is recognized.
        drop(reopened);
        let bytes = std::fs::read(database).unwrap();
        for canary in [
            "private-prompt-canary",
            "base64-image-canary",
            "signed-url-canary",
            "credential-canary",
            "req-910",
        ] {
            assert!(!bytes.windows(canary.len()).any(|w| w == canary.as_bytes()));
        }
    }

    #[test]
    fn flux_tampered_dimension_evidence_fails_before_claim_attempt_or_transport() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::{
                contract::OutputDimensions,
                http_kernel::{ArtifactDownloadPolicy, InvocationDeadline},
                pack::{Archetype, ArtifactFetchError},
                pack_async::AsyncPollEngine,
                pack_sync::{SyncTransport, TransportFailure, TransportResponse},
                verified_packs::verified_packs,
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use serde_json::{json, Value};
        use std::{
            collections::BTreeMap,
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };
        use tempfile::tempdir;

        struct Secrets;
        impl SecretProvider for Secrets {
            fn resolve(&self, _: &SecretReference) -> Result<ProviderSecret, SecretError> {
                Ok(crate::secrets::secret_for_test("flux-fixture-secret"))
            }
        }
        #[derive(Clone)]
        struct Transport(Arc<AtomicUsize>);
        impl SyncTransport for Transport {
            fn post_json(
                &self,
                _: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                _: &Value,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                self.0.fetch_add(1, Ordering::SeqCst);
                unreachable!("invalid frozen dimensions must not reach FLUX submission")
            }
            fn get_json(
                &self,
                _: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                self.0.fetch_add(1, Ordering::SeqCst);
                unreachable!("invalid frozen dimensions must not reach FLUX polling")
            }
            fn download(
                &self,
                _: &reqwest::Url,
                _: &ArtifactDownloadPolicy,
                _: InvocationDeadline,
            ) -> Result<Vec<u8>, ArtifactFetchError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                unreachable!("invalid frozen dimensions must not fetch FLUX artifacts")
            }
        }
        #[derive(Default)]
        struct Hubu {
            claims: AtomicUsize,
        }
        impl HubuActivities for Hubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                self.claims.fetch_add(1, Ordering::SeqCst);
                Ok("claim".into())
            }
            fn validate_claim(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                _: i64,
            ) -> Result<String, WorkflowActivityError> {
                unreachable!()
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
        }

        let flux = verified_packs()
            .into_iter()
            .find(|pack| pack.pack_id() == "bfl-flux-2")
            .unwrap();
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 2,
            "provider_configs": flux.provider_configs(
                &SecretReference::new("gongbu.flux", "fixture").unwrap()
            ),
        }))
        .unwrap();
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "catalog_version": flux.models()[0].pricing_version,
                "rules": flux.pricing_rules(),
            }))
            .unwrap(),
        )
        .unwrap();
        let request = NormalizedRequest::new("flux", "flux-2-pro")
            .with_quantity("image_count", Some(1))
            .with_selector("image_size", Some("1k".into()))
            .with_output_dimensions(Some(OutputDimensions {
                width: 1024,
                height: 1024,
            }));
        let snapshot = pricing.snapshot(&request).unwrap();
        let target = targets
            .resolve("image_generation", "flux", "flux2_api", "flux-2-pro")
            .unwrap();
        let repository = Repository::in_memory().unwrap();
        let params = |operation_key: &str, input: Value, snapshot: Value| CreateExecutionParams {
            account_id: "account".into(),
            operation_key: operation_key.into(),
            hubu_authorization_id: format!("token-{operation_key}"),
            hubu_claim_id: None,
            hubu_token_reference: HubuTokenReference::new(format!("token-{operation_key}"))
                .unwrap(),
            authorized_units: 3_0000,
            authorization_currency: "USD".into(),
            normalized_input: input,
            input_hash: format!("hash-{operation_key}"),
            input_schema_version: 1,
            target: target.target_key().canonical_name(),
            config_version: target.provider_config_version.clone(),
            workload_type: "image_generation".into(),
            provider: "flux".into(),
            adapter: "flux2_api".into(),
            model: "flux-2-pro".into(),
            provider_config_version: target.provider_config_version.clone(),
            provider_config_digest: target.digest().into(),
            pricing_snapshot: snapshot,
            pricing_schema_version: 3,
            execution_scope: None,
            created_at: "now".into(),
        };
        let input_mismatch = repository
            .create_execution(&params(
                "flux-input-mismatch",
                json!({"prompt":"cat","image_count":1,"image_size":"2k","options":{"width":1920,"height":1088}}),
                serde_json::to_value(&snapshot).unwrap(),
            ))
            .unwrap();
        let current_missing_dimensions = repository
            .create_execution(&params(
                "flux-current-missing-dimensions",
                json!({"prompt":"cat","image_count":1,"image_size":"1k"}),
                serde_json::to_value(&snapshot).unwrap(),
            ))
            .unwrap();
        let mut selector_rule_mismatch = serde_json::to_value(&snapshot).unwrap();
        selector_rule_mismatch["selector"]["image_size"] = json!("2k");
        let selector_rule_mismatch = repository
            .create_execution(&params(
                "flux-selector-rule-mismatch",
                json!({"prompt":"cat","image_count":1,"image_size":"2k","options":{"width":1024,"height":1024}}),
                selector_rule_mismatch,
            ))
            .unwrap();
        let mut legacy_snapshot = serde_json::to_value(&snapshot).unwrap();
        legacy_snapshot
            .as_object_mut()
            .unwrap()
            .remove("output_dimensions");
        let legacy_conflict = repository
            .create_execution(&params(
                "flux-legacy-conflict",
                json!({"prompt":"cat","image_count":1,"image_size":"1k","options":{"width":2048,"height":2048}}),
                legacy_snapshot.clone(),
            ))
            .unwrap();
        let legacy_partial = repository
            .create_execution(&params(
                "flux-legacy-partial",
                json!({"prompt":"cat","image_count":1,"image_size":"1k","options":{"width":1024}}),
                legacy_snapshot.clone(),
            ))
            .unwrap();
        let legacy_invalid_multiple = repository
            .create_execution(&params(
                "flux-legacy-invalid-multiple",
                json!({"prompt":"cat","image_count":1,"image_size":"1k","options":{"width":1024,"height":1000}}),
                legacy_snapshot.clone(),
            ))
            .unwrap();
        let legacy_selector_mismatch = repository
            .create_execution(&params(
                "flux-legacy-selector-mismatch",
                json!({"prompt":"cat","image_count":1,"image_size":"2k"}),
                legacy_snapshot.clone(),
            ))
            .unwrap();
        let mut selectorless_legacy_snapshot = legacy_snapshot;
        selectorless_legacy_snapshot
            .as_object_mut()
            .unwrap()
            .remove("selector");
        let legacy_missing_selector = repository
            .create_execution(&params(
                "flux-legacy-missing-selector",
                json!({"prompt":"cat","image_count":1,"image_size":"1k"}),
                selectorless_legacy_snapshot,
            ))
            .unwrap();

        let transport_calls = Arc::new(AtomicUsize::new(0));
        let mut registry = ProviderRegistry::new();
        let fixture_calls = transport_calls.clone();
        registry.register_pack(
            verified_packs()
                .into_iter()
                .find(|pack| pack.pack_id() == "bfl-flux-2")
                .unwrap(),
        );
        registry.register_pack_engine(Archetype::AsyncPoll, move |target, pack| {
            Ok(Arc::new(AsyncPollEngine::new(
                pack.clone(),
                &target.model,
                Transport(fixture_calls.clone()),
                ArtifactLimits::default().max_encoded_bytes,
            )?))
        });
        let providers = ValidatedProviderCatalog::bind(targets, pricing, &registry).unwrap();
        let root = tempdir().unwrap();
        let hubu = Arc::new(Hubu::default());
        let runner = PersistedExecutionRunner::new(
            repository.clone(),
            hubu.clone(),
            Arc::new(GenericProviderActivities::new(
                repository.clone(),
                providers,
                Arc::new(Secrets),
                hubu.clone(),
            )),
            Arc::new(ArtifactServiceActivities::new(
                ArtifactService::new(
                    repository.clone(),
                    LocalFsStorage::new(root.path()),
                    ArtifactLimits::default(),
                ),
                || "now".into(),
            )),
            || "now".into(),
        );
        for execution in [
            input_mismatch,
            current_missing_dimensions,
            selector_rule_mismatch,
            legacy_conflict,
            legacy_partial,
            legacy_invalid_multiple,
            legacy_selector_mismatch,
            legacy_missing_selector,
        ] {
            assert_eq!(
                runner.run_execution(&execution.execution_id).unwrap(),
                "failed"
            );
            assert!(repository
                .get_provider_attempt_for_execution(&execution.execution_id)
                .is_err());
        }
        assert_eq!(hubu.claims.load(Ordering::SeqCst), 0);
        assert_eq!(transport_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn signed_claim_conformance_with_managed_flux_and_no_provider_contact() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::{
                contract::OutputDimensions,
                http_kernel::{ArtifactDownloadPolicy, InvocationDeadline},
                pack::{Archetype, ArtifactFetchError},
                pack_async::AsyncPollEngine,
                pack_sync::{SyncTransport, TransportFailure, TransportResponse},
                verified_packs::verified_packs,
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use serde_json::{json, Value};
        use std::{
            collections::BTreeMap,
            fs,
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };
        use tempfile::tempdir;

        struct Secrets {
            calls: AtomicUsize,
            locked: bool,
            available: bool,
        }
        impl SecretProvider for Secrets {
            fn resolve(&self, reference: &SecretReference) -> Result<ProviderSecret, SecretError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(reference.service(), "gongbu.bfl.test");
                assert_eq!(reference.account(), "hub-172-fixture");
                if self.locked {
                    return Err(SecretError::VaultLocked);
                }
                if self.available {
                    Ok(crate::secrets::secret_for_test(
                        "synthetic-managed-flux-fixture",
                    ))
                } else {
                    Err(SecretError::Unavailable)
                }
            }
        }

        #[derive(Clone)]
        struct Transport(Arc<AtomicUsize>);
        impl SyncTransport for Transport {
            fn post_json(
                &self,
                _: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                _: &Value,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                self.0.fetch_add(1, Ordering::SeqCst);
                unreachable!("managed FLUX preflight rejection must not submit")
            }
            fn get_json(
                &self,
                _: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                self.0.fetch_add(1, Ordering::SeqCst);
                unreachable!("managed FLUX preflight rejection must not poll")
            }
            fn download(
                &self,
                _: &reqwest::Url,
                _: &ArtifactDownloadPolicy,
                _: InvocationDeadline,
            ) -> Result<Vec<u8>, ArtifactFetchError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                unreachable!("managed FLUX preflight rejection must not fetch")
            }
        }

        #[derive(Default)]
        struct Hubu {
            preflights: AtomicUsize,
            claims: AtomicUsize,
            settlements: AtomicUsize,
            releases: AtomicUsize,
        }
        impl HubuActivities for Hubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                self.preflights.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                self.claims.fetch_add(1, Ordering::SeqCst);
                Ok("fixture-claim".into())
            }
            fn validate_claim(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                _: i64,
            ) -> Result<String, WorkflowActivityError> {
                self.settlements.fetch_add(1, Ordering::SeqCst);
                Ok("settlement-must-not-be-created".into())
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                self.releases.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let document: Value = serde_json::from_str(include_str!(
            "../../../contracts/provider-contracts-v1.json"
        ))
        .unwrap();
        let contract_definition = document["contracts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|contract| contract["contract"] == "hubu.flux-2-pro.text-to-image/v1")
            .unwrap();
        let policies = &contract_definition["policies"];
        let mut target_document = contract_definition["target"].clone();
        target_document["secret_service"] = json!("gongbu.bfl.test");
        target_document["secret_account"] = json!("hub-172-fixture");
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 3,
            "contract_bindings": [{
                "contract": contract_definition["contract"],
                "pricing_version": contract_definition["pricing_version"],
                "poll_policy": policies["poll"],
                "artifact_delivery_policy": policies["artifact_delivery"],
                "recovery_policy": policies["recovery"],
                "generation_retries": policies["generation_retries"],
                "fallback": policies["fallback"]
            }],
            "provider_configs": [target_document]
        }))
        .unwrap();
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "catalog_version": contract_definition["pricing_version"],
                "rules": contract_definition["pricing_rules"]
            }))
            .unwrap(),
        )
        .unwrap();
        let target = targets
            .resolve("image_generation", "flux", "flux2_api", "flux-2-pro")
            .unwrap();
        let target_name = target.target_key().canonical_name();
        let target_version = target.provider_config_version.clone();
        let target_digest = target.digest().to_owned();
        let request = NormalizedRequest::new("flux", "flux-2-pro")
            .with_quantity("image_count", Some(1))
            .with_selector("image_size", Some("1k".into()))
            .with_output_dimensions(Some(OutputDimensions {
                width: 1024,
                height: 1024,
            }));
        let snapshot = pricing
            .snapshot_for_target(&target.target_key(), &request)
            .unwrap();
        assert_eq!(target_version, "hubu-flux-2-pro-t2i-2026-08-28-v1");
        assert_eq!(snapshot.catalog_version, "bfl-flux-2-pro-usd-2026-08-28-v1");
        assert_eq!(snapshot.pricing_rule_id, "bfl-flux-2-pro-1k-2026-08-28-v1");
        assert_eq!(snapshot.estimated_units, 3_0000);

        let transport_calls = Arc::new(AtomicUsize::new(0));
        let mut registry = ProviderRegistry::new();
        let fixture_calls = transport_calls.clone();
        registry.register_pack(
            verified_packs()
                .into_iter()
                .find(|pack| pack.pack_id() == "bfl-flux-2")
                .unwrap(),
        );
        registry.register_pack_engine(Archetype::AsyncPoll, move |target, pack| {
            Ok(Arc::new(AsyncPollEngine::new(
                pack.clone(),
                &target.model,
                Transport(fixture_calls.clone()),
                ArtifactLimits::default().max_encoded_bytes,
            )?))
        });
        let providers = ValidatedProviderCatalog::bind(targets, pricing, &registry).unwrap();
        let repository = Repository::in_memory().unwrap();
        let create = |suffix: &str| {
            let scope = crate::execution_scope::for_target("flux", "flux2_api").unwrap();
            let params = CreateExecutionParams {
                account_id: "account".into(),
                operation_key: format!("hubu-decision:qualification-{suffix}"),
                hubu_authorization_id: format!("token-{suffix}"),
                hubu_claim_id: None,
                hubu_token_reference: HubuTokenReference::new(format!("token-{suffix}")).unwrap(),
                authorized_units: 3_0000,
                authorization_currency: "USD".into(),
                normalized_input: json!({
                    "prompt":"small blue circle","image_count":1,"image_size":"1k",
                    "options":{"width":1024,"height":1024}
                }),
                input_hash: format!("hash-{suffix}"),
                input_schema_version: 1,
                target: target_name.clone(),
                config_version: target_version.clone(),
                workload_type: "image_generation".into(),
                provider: "flux".into(),
                adapter: "flux2_api".into(),
                model: "flux-2-pro".into(),
                provider_config_version: target_version.clone(),
                provider_config_digest: target_digest.clone(),
                pricing_snapshot: serde_json::to_value(&snapshot).unwrap(),
                pricing_schema_version: i64::from(snapshot.schema_version),
                execution_scope: Some(scope.clone()),
                created_at: "2026-08-28T20:00:00Z".into(),
            };
            repository
                .create_execution_with_authorization(
                    &params,
                    &crate::execution::HubuAuthorizationSnapshot {
                        account_id: params.account_id.clone(),
                        agent_id: "agent".into(),
                        operation_key: params.operation_key.clone(),
                        decision_id: format!("qualification-{suffix}"),
                        spend_auth_token_id: params.hubu_authorization_id.clone(),
                        amount_units: params.authorized_units,
                        currency: params.authorization_currency.clone(),
                        execution_scope: scope,
                        lease_profile: "default".into(),
                        expires_at: "2099-01-01T00:00:00Z".into(),
                        authorization_status: "available".into(),
                        task_id: None,
                        reason: "conformance".into(),
                    },
                )
                .unwrap()
        };
        let missing_credential = create("missing-credential");
        let invalid_artifact_root = create("invalid-artifact-root");
        let hubu = Arc::new(Hubu::default());

        let valid_root = tempdir().unwrap();
        for (locked, code) in [(false, "provider_key_missing"), (true, "vault_locked")] {
            let credential_execution = if locked {
                create("locked-credential")
            } else {
                missing_credential.clone()
            };
            let missing_secrets = Arc::new(Secrets {
                calls: AtomicUsize::new(0),
                available: false,
                locked,
            });
            let missing_runner = PersistedExecutionRunner::new(
                repository.clone(),
                hubu.clone(),
                Arc::new(GenericProviderActivities::new(
                    repository.clone(),
                    providers.clone(),
                    missing_secrets.clone(),
                    hubu.clone(),
                )),
                Arc::new(ArtifactServiceActivities::new(
                    ArtifactService::new(
                        repository.clone(),
                        LocalFsStorage::new(valid_root.path()),
                        ArtifactLimits::default(),
                    ),
                    || "now".into(),
                )),
                || "now".into(),
            );
            assert_eq!(
                missing_runner
                    .run_execution(&credential_execution.execution_id)
                    .unwrap(),
                "released"
            );
            assert_eq!(
                repository
                    .get_provider_attempt_for_execution(&credential_execution.execution_id)
                    .unwrap()
                    .failure_code
                    .as_deref(),
                Some(code)
            );
            assert_eq!(missing_secrets.calls.load(Ordering::SeqCst), 1);

            let refused = repository
                .get_execution(&credential_execution.execution_id)
                .unwrap();
            assert_eq!(refused.failure_code.as_deref(), Some(code));
            assert!(refused
                .failure_message_redacted
                .unwrap()
                .contains("Do not retry"));
        }
        let blocked = tempdir().unwrap();
        let blocker = blocked.path().join("not-a-directory");
        fs::write(&blocker, b"blocked").unwrap();
        let available_secrets = Arc::new(Secrets {
            calls: AtomicUsize::new(0),
            available: true,
            locked: false,
        });
        crate::hubu::tests::exercise_signed_claim_refusals(
            &repository,
            create,
            &GenericProviderActivities::new(
                repository.clone(),
                providers.clone(),
                available_secrets.clone(),
                hubu.clone(),
            ),
            &ArtifactServiceActivities::new(
                ArtifactService::new(
                    repository.clone(),
                    LocalFsStorage::new(valid_root.path()),
                    ArtifactLimits::default(),
                ),
                || "now".into(),
            ),
        );
        assert_eq!(available_secrets.calls.load(Ordering::SeqCst), 0);
        assert_eq!(transport_calls.load(Ordering::SeqCst), 0);
        let artifact_runner = PersistedExecutionRunner::new(
            repository.clone(),
            hubu.clone(),
            Arc::new(GenericProviderActivities::new(
                repository.clone(),
                providers,
                available_secrets.clone(),
                hubu.clone(),
            )),
            Arc::new(ArtifactServiceActivities::new(
                ArtifactService::new(
                    repository.clone(),
                    LocalFsStorage::new(blocker.join("artifacts")),
                    ArtifactLimits::default(),
                ),
                || "now".into(),
            )),
            || "now".into(),
        );
        assert_eq!(
            artifact_runner
                .run_execution(&invalid_artifact_root.execution_id)
                .unwrap(),
            "failed"
        );
        assert_eq!(
            repository
                .get_execution(&invalid_artifact_root.execution_id)
                .unwrap()
                .failure_code
                .as_deref(),
            Some("artifact_preflight_failed")
        );
        assert_eq!(available_secrets.calls.load(Ordering::SeqCst), 0);

        assert!(repository
            .get_provider_attempt_for_execution(&invalid_artifact_root.execution_id)
            .is_err());
        for execution in [&missing_credential, &invalid_artifact_root] {
            assert_eq!(
                repository
                    .count_artifacts_for_execution(&execution.execution_id)
                    .unwrap(),
                0
            );
            assert!(repository
                .get_receipt_for_execution(&execution.execution_id)
                .is_err());
        }
        assert_eq!(hubu.preflights.load(Ordering::SeqCst), 3);
        assert_eq!(hubu.claims.load(Ordering::SeqCst), 2);
        assert_eq!(hubu.settlements.load(Ordering::SeqCst), 0);
        assert_eq!(hubu.releases.load(Ordering::SeqCst), 2);
        assert_eq!(transport_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn sync_pack_engine_settles_once_and_replay_never_calls_the_provider_again() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::{
                http_kernel::{ArtifactDownloadPolicy, InvocationDeadline},
                pack::{Archetype, ArtifactFetchError, Pack},
                pack_sync::{SyncFixedEngine, SyncTransport, TransportFailure, TransportResponse},
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use base64::Engine as _;
        use image::{DynamicImage, ImageFormat, RgbaImage};
        use serde_json::json;
        use std::{
            collections::BTreeMap,
            io::Cursor,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Mutex,
            },
            time::Duration,
        };
        use tempfile::tempdir;

        struct Secrets;
        impl SecretProvider for Secrets {
            fn resolve(&self, _: &SecretReference) -> Result<ProviderSecret, SecretError> {
                Ok(crate::secrets::secret_for_test("pack-secret"))
            }
        }

        // Succeeds for "a lighthouse"; loses the response for anything else.
        #[derive(Clone, Default)]
        struct Transport {
            posts: Arc<Mutex<Vec<String>>>,
            png: Vec<u8>,
        }
        impl SyncTransport for Transport {
            fn post_json(
                &self,
                _: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                body: &serde_json::Value,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                let prompt = body["input"][0]["text"].as_str().unwrap().to_owned();
                self.posts.lock().unwrap().push(prompt.clone());
                if prompt != "a lighthouse" {
                    return Err(TransportFailure::UnknownOutcome {
                        request_id: Some("lost-1".into()),
                    });
                }
                let data = base64::engine::general_purpose::STANDARD.encode(&self.png);
                Ok(TransportResponse {
                    status: 200,
                    headers: BTreeMap::from([("x-goog-request-id".into(), "req-ok".into())]),
                    body: json!({"cost": 0, "steps": [{"type": "model_output", "content": [
                        {"type": "image", "mime_type": "image/png", "data": data}
                    ]}]}),
                })
            }
            fn download(
                &self,
                _: &reqwest::Url,
                _: &ArtifactDownloadPolicy,
                _: InvocationDeadline,
            ) -> Result<Vec<u8>, ArtifactFetchError> {
                Err(ArtifactFetchError::Failed)
            }
        }

        #[derive(Default)]
        struct Hubu(AtomicUsize, Mutex<Vec<i64>>);
        impl HubuActivities for Hubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                Ok("claim".into())
            }
            fn validate_claim(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                units: i64,
            ) -> Result<String, WorkflowActivityError> {
                self.1.lock().unwrap().push(units);
                Ok(format!(
                    "settlement-{}",
                    self.0.fetch_add(1, Ordering::SeqCst)
                ))
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
        }

        let source = include_str!("../../../fixtures/packs/inline-image.toml")
            .replace("[response]", "[response]\nreported_cost = \"/cost\"");
        let pack = Pack::from_toml_str(&source).unwrap();
        let secret = SecretReference::new("gongbu.inline-image", "fixture").unwrap();
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 2,
            "provider_configs": pack.provider_configs(&secret),
        }))
        .unwrap();
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "catalog_version": pack.models()[0].pricing_version,
                "rules": pack.pricing_rules(),
            }))
            .unwrap(),
        )
        .unwrap();
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::new(1, 1))
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let transport = Transport {
            png,
            ..Default::default()
        };
        let mut registry = ProviderRegistry::new();
        registry.register_pack(pack.clone());
        let engine_transport = transport.clone();
        registry.register_pack_engine(Archetype::SyncFixed, move |target, pack| {
            Ok(Arc::new(SyncFixedEngine::new(
                pack.clone(),
                &target.model,
                engine_transport.clone(),
                ArtifactLimits::default().max_encoded_bytes,
            )?))
        });
        let providers =
            ValidatedProviderCatalog::bind(targets.clone(), pricing.clone(), &registry).unwrap();
        let repository = Repository::in_memory().unwrap();
        let model = &pack.models()[0];
        let target = targets
            .resolve_active(&pack.target_key(model))
            .unwrap()
            .clone();
        let create = |operation: &str, prompt: &str| {
            let input = json!({"prompt": prompt, "image_size": "2k"});
            let request = pack.prepare(&model.model, &input).unwrap().request;
            let snapshot = pricing
                .snapshot_for_target(&target.target_key(), &request)
                .unwrap();
            repository
                .create_execution(&CreateExecutionParams {
                    account_id: "account".into(),
                    operation_key: operation.into(),
                    hubu_authorization_id: format!("token-{operation}"),
                    hubu_claim_id: Some(format!("claim-{operation}")),
                    hubu_token_reference: HubuTokenReference::new(format!("token-{operation}"))
                        .unwrap(),
                    authorized_units: snapshot.estimated_units,
                    authorization_currency: "USD".into(),
                    normalized_input: input,
                    input_hash: format!("hash-{operation}"),
                    input_schema_version: 1,
                    target: target.target_key().canonical_name(),
                    config_version: target.provider_config_version.clone(),
                    workload_type: target.workload_type.clone(),
                    provider: target.provider.clone(),
                    adapter: target.adapter.clone(),
                    model: target.model.clone(),
                    provider_config_version: target.provider_config_version.clone(),
                    provider_config_digest: target.digest().into(),
                    pricing_snapshot: serde_json::to_value(&snapshot).unwrap(),
                    pricing_schema_version: i64::from(snapshot.schema_version),
                    execution_scope: None,
                    created_at: "now".into(),
                })
                .unwrap()
        };
        let delivered = create("pack-ok", "a lighthouse");
        let lost = create("pack-lost", "a storm");
        let root = tempdir().unwrap();
        let artifacts = ArtifactService::new(
            repository.clone(),
            LocalFsStorage::new(root.path()),
            ArtifactLimits::default(),
        );
        let hubu = Arc::new(Hubu::default());
        let runner = provider_execution_runner(
            repository.clone(),
            hubu.clone(),
            artifacts.clone(),
            providers,
            Arc::new(Secrets),
            || "now".into(),
        );
        for _ in 0..2 {
            assert_eq!(
                runner.run_execution(&delivered.execution_id, None).unwrap(),
                "succeeded"
            );
            assert_eq!(
                runner.run_execution(&lost.execution_id, None).unwrap(),
                "reconciliation_required"
            );
        }
        // One provider call per execution, however often it is replayed.
        assert_eq!(
            transport.posts.lock().unwrap().as_slice(),
            ["a lighthouse", "a storm"]
        );
        // 10.1¢ for one 2k image, settled exactly once.
        assert_eq!(hubu.1.lock().unwrap().as_slice(), [101_000]);
        assert_eq!(
            repository
                .get_receipt_for_execution(&delivered.execution_id)
                .unwrap()
                .settlement_units,
            101_000
        );
        assert_eq!(
            artifacts
                .list_for_account(&delivered.execution_id, "account")
                .unwrap()
                .len(),
            1
        );
        assert!(artifacts
            .list_for_account(&lost.execution_id, "account")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn megapixel_pack_settles_from_the_delivered_image_size() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::{
                http_kernel::{ArtifactDownloadPolicy, InvocationDeadline},
                pack::{Archetype, ArtifactFetchError, Pack},
                pack_sync::{SyncFixedEngine, SyncTransport, TransportFailure, TransportResponse},
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use base64::Engine as _;
        use image::{GrayImage, ImageFormat};
        use serde_json::json;
        use std::{collections::BTreeMap, io::Cursor, sync::Mutex, time::Duration};
        use tempfile::tempdir;

        struct Secrets;
        impl SecretProvider for Secrets {
            fn resolve(&self, _: &SecretReference) -> Result<ProviderSecret, SecretError> {
                Ok(crate::secrets::secret_for_test("pack-secret"))
            }
        }

        // Delivers the requested size, or half of it for "a small banner".
        #[derive(Clone, Default)]
        struct Transport(Arc<Mutex<Vec<(u64, u64)>>>);
        impl SyncTransport for Transport {
            fn post_json(
                &self,
                _: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                body: &serde_json::Value,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                let (width, height) = (
                    body["width"].as_u64().unwrap(),
                    body["height"].as_u64().unwrap(),
                );
                self.0.lock().unwrap().push((width, height));
                let shrink = if body["prompt"] == "a small banner" {
                    2
                } else {
                    1
                };
                let mut png = Vec::new();
                GrayImage::new((width / shrink) as u32, (height / shrink) as u32)
                    .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
                    .unwrap();
                Ok(TransportResponse {
                    status: 200,
                    headers: BTreeMap::from([("x-request-id".into(), format!("mp-req-{shrink}"))]),
                    body: json!({"images": [
                        {"b64": base64::engine::general_purpose::STANDARD.encode(&png)}
                    ]}),
                })
            }
            fn download(
                &self,
                _: &reqwest::Url,
                _: &ArtifactDownloadPolicy,
                _: InvocationDeadline,
            ) -> Result<Vec<u8>, ArtifactFetchError> {
                Err(ArtifactFetchError::Failed)
            }
        }

        #[derive(Default)]
        struct Hubu(Mutex<Vec<i64>>);
        impl HubuActivities for Hubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                Ok("claim".into())
            }
            fn validate_claim(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                units: i64,
            ) -> Result<String, WorkflowActivityError> {
                let mut settled = self.0.lock().unwrap();
                settled.push(units);
                Ok(format!("settlement-{}", settled.len()))
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
        }

        let pack =
            Pack::from_toml_str(include_str!("../../../fixtures/packs/megapixel-image.toml"))
                .unwrap();
        let secret = SecretReference::new("gongbu.megapixel-image", "fixture").unwrap();
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 2,
            "provider_configs": pack.provider_configs(&secret),
        }))
        .unwrap();
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "catalog_version": pack.models()[0].pricing_version,
                "rules": pack.pricing_rules(),
            }))
            .unwrap(),
        )
        .unwrap();
        let transport = Transport::default();
        let mut registry = ProviderRegistry::new();
        registry.register_pack(pack.clone());
        let engine_transport = transport.clone();
        registry.register_pack_engine(Archetype::SyncFixed, move |target, pack| {
            Ok(Arc::new(SyncFixedEngine::new(
                pack.clone(),
                &target.model,
                engine_transport.clone(),
                ArtifactLimits::default().max_encoded_bytes,
            )?))
        });
        let providers =
            ValidatedProviderCatalog::bind(targets.clone(), pricing.clone(), &registry).unwrap();
        let repository = Repository::in_memory().unwrap();
        let model = &pack.models()[0];
        let target = targets
            .resolve_active(&pack.target_key(model))
            .unwrap()
            .clone();
        let create = |operation: &str, prompt: &str| {
            let input = json!({"prompt": prompt, "image_size": "2k", "aspect_ratio": "16:9"});
            let request = pack.prepare(&model.model, &input).unwrap().request;
            let snapshot = pricing
                .snapshot_for_target(&target.target_key(), &request)
                .unwrap();
            assert_eq!(snapshot.estimated_units, 75_000);
            repository
                .create_execution(&CreateExecutionParams {
                    account_id: "account".into(),
                    operation_key: operation.into(),
                    hubu_authorization_id: format!("token-{operation}"),
                    hubu_claim_id: Some(format!("claim-{operation}")),
                    hubu_token_reference: HubuTokenReference::new(format!("token-{operation}"))
                        .unwrap(),
                    authorized_units: snapshot.estimated_units,
                    authorization_currency: "USD".into(),
                    normalized_input: input,
                    input_hash: format!("hash-{operation}"),
                    input_schema_version: 1,
                    target: target.target_key().canonical_name(),
                    config_version: target.provider_config_version.clone(),
                    workload_type: target.workload_type.clone(),
                    provider: target.provider.clone(),
                    adapter: target.adapter.clone(),
                    model: target.model.clone(),
                    provider_config_version: target.provider_config_version.clone(),
                    provider_config_digest: target.digest().into(),
                    pricing_snapshot: serde_json::to_value(&snapshot).unwrap(),
                    pricing_schema_version: i64::from(snapshot.schema_version),
                    execution_scope: None,
                    created_at: "now".into(),
                })
                .unwrap()
        };
        let full = create("mp-full", "a banner");
        let small = create("mp-small", "a small banner");
        let root = tempdir().unwrap();
        let artifacts = ArtifactService::new(
            repository.clone(),
            LocalFsStorage::new(root.path()),
            ArtifactLimits::default(),
        );
        let hubu = Arc::new(Hubu::default());
        let runner = provider_execution_runner(
            repository.clone(),
            hubu.clone(),
            artifacts,
            providers,
            Arc::new(Secrets),
            || "now".into(),
        );
        for execution in [&full, &small] {
            assert_eq!(
                runner.run_execution(&execution.execution_id, None).unwrap(),
                "succeeded"
            );
        }
        // Both asked for the certified 2k 16:9 size.
        assert_eq!(
            transport.0.lock().unwrap().as_slice(),
            [(2688, 1536), (2688, 1536)]
        );
        // 7.5¢ for 4 billed megapixels; 3¢ for the 1344 × 768 image that
        // came back instead, which is one megapixel.
        assert_eq!(hubu.0.lock().unwrap().as_slice(), [75_000, 30_000]);
        for (execution, units) in [(&full, 75_000), (&small, 30_000)] {
            assert_eq!(
                repository
                    .get_receipt_for_execution(&execution.execution_id)
                    .unwrap()
                    .settlement_units,
                units
            );
        }
    }

    #[test]
    fn async_pack_engine_polls_settles_once_and_replay_never_resubmits() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::{
                http_kernel::{ArtifactDownloadPolicy, InvocationDeadline},
                pack::{Archetype, ArtifactFetchError, Pack},
                pack_async::AsyncPollEngine,
                pack_sync::{SyncTransport, TransportFailure, TransportResponse},
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use image::{DynamicImage, ImageFormat, RgbaImage};
        use serde_json::json;
        use std::{
            collections::BTreeMap,
            io::Cursor,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Mutex,
            },
            time::Duration,
        };
        use tempfile::tempdir;

        struct Secrets;
        impl SecretProvider for Secrets {
            fn resolve(&self, _: &SecretReference) -> Result<ProviderSecret, SecretError> {
                Ok(crate::secrets::secret_for_test("pack-secret"))
            }
        }

        // Normal jobs need polling. The inline case returns a URL in the
        // submission response. A lost response never authorizes a retry.
        #[derive(Clone, Default)]
        struct Transport {
            posts: Arc<Mutex<Vec<String>>>,
            polls: Arc<Mutex<Vec<String>>>,
            png: Vec<u8>,
        }
        impl SyncTransport for Transport {
            fn post_json(
                &self,
                _: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                body: &serde_json::Value,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                let prompt = body["prompt"].as_str().unwrap().to_owned();
                self.posts.lock().unwrap().push(prompt.clone());
                if prompt == "instant" {
                    return Ok(TransportResponse {
                        status: 200,
                        headers: BTreeMap::from([("x-request-id".into(), "req-inline".into())]),
                        body: json!({"id":"job-inline","status":"Ready",
                            "result":{"sample":"https://delivery.us1.async-image.test/out.png"}}),
                    });
                }
                if prompt != "a lighthouse" {
                    return Err(TransportFailure::UnknownOutcome { request_id: None });
                }
                Ok(TransportResponse {
                    status: 200,
                    headers: BTreeMap::from([("x-request-id".into(), "req-ok".into())]),
                    body: json!({"id": "job-1",
                        "polling_url": "https://api.us.async-image.test/v1/get_result?id=job-1"}),
                })
            }
            fn get_json(
                &self,
                url: &reqwest::Url,
                _: (&str, &str),
                _: &BTreeMap<String, String>,
                _: Duration,
            ) -> Result<TransportResponse, TransportFailure> {
                self.polls.lock().unwrap().push(url.to_string());
                Ok(TransportResponse {
                    status: 200,
                    headers: BTreeMap::from([("x-request-id".into(), "req-poll".into())]),
                    body: json!({"id": "job-1", "status": "Ready",
                        "result": {"sample": "https://delivery.us1.async-image.test/out.png"}}),
                })
            }
            fn download(
                &self,
                url: &reqwest::Url,
                policy: &ArtifactDownloadPolicy,
                _: InvocationDeadline,
            ) -> Result<Vec<u8>, ArtifactFetchError> {
                policy
                    .validate_url(url)
                    .map_err(|_| ArtifactFetchError::Failed)?;
                Ok(self.png.clone())
            }
        }

        #[derive(Default)]
        struct Hubu {
            settlements: Mutex<Vec<i64>>,
            reads: AtomicUsize,
            inline_checks: AtomicUsize,
        }
        impl HubuActivities for Hubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                Ok("claim".into())
            }
            fn validate_claim(&self, execution: &Execution) -> Result<(), WorkflowActivityError> {
                if execution.operation_key == "async-inline" {
                    self.inline_checks.fetch_add(1, Ordering::SeqCst);
                }
                // Simulate rotation after checkpointing. A stale submission
                // grant can no longer authorize any reads.
                if execution.operation_key == "async-ok" && self.reads.load(Ordering::SeqCst) > 0 {
                    return Err(WorkflowActivityError::Proven(
                        "authorization_signature_invalid".into(),
                    ));
                }
                Ok(())
            }
            fn verify_provider_access(
                &self,
                execution: &Execution,
                access: ProviderAccess,
            ) -> Result<(), WorkflowActivityError> {
                if matches!(access, ProviderAccess::Poll) {
                    assert_eq!(execution.operation_key, "async-ok");
                    self.reads.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                units: i64,
            ) -> Result<String, WorkflowActivityError> {
                let mut settlements = self.settlements.lock().unwrap();
                settlements.push(units);
                Ok(format!("settlement-{}", settlements.len()))
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
        }

        let pack =
            Pack::from_toml_str(include_str!("../../../fixtures/packs/async-image.toml")).unwrap();
        let secret = SecretReference::new("gongbu.async-image", "fixture").unwrap();
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 2,
            "provider_configs": pack.provider_configs(&secret),
        }))
        .unwrap();
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "catalog_version": pack.models()[0].pricing_version,
                "rules": pack.pricing_rules(),
            }))
            .unwrap(),
        )
        .unwrap();
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::new(1, 1))
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let transport = Transport {
            png,
            ..Default::default()
        };
        let mut registry = ProviderRegistry::new();
        registry.register_pack(pack.clone());
        let engine_transport = transport.clone();
        registry.register_pack_engine(Archetype::AsyncPoll, move |target, pack| {
            Ok(Arc::new(AsyncPollEngine::new(
                pack.clone(),
                &target.model,
                engine_transport.clone(),
                ArtifactLimits::default().max_encoded_bytes,
            )?))
        });
        let providers =
            ValidatedProviderCatalog::bind(targets.clone(), pricing.clone(), &registry).unwrap();
        let repository = Repository::in_memory().unwrap();
        let model = &pack.models()[0];
        let target = targets
            .resolve_active(&pack.target_key(model))
            .unwrap()
            .clone();
        let create = |operation: &str, prompt: &str| {
            // `output_format` is a pack parameter outside the image input shape;
            // the pack engine, not the image schema, validates it.
            let input = json!({"prompt": prompt, "output_format": "png"});
            let request = pack.prepare(&model.model, &input).unwrap().request;
            let snapshot = pricing
                .snapshot_for_target(&target.target_key(), &request)
                .unwrap();
            repository
                .create_execution(&CreateExecutionParams {
                    account_id: "account".into(),
                    operation_key: operation.into(),
                    hubu_authorization_id: format!("token-{operation}"),
                    hubu_claim_id: Some(format!("claim-{operation}")),
                    hubu_token_reference: HubuTokenReference::new(format!("token-{operation}"))
                        .unwrap(),
                    authorized_units: snapshot.estimated_units,
                    authorization_currency: "USD".into(),
                    normalized_input: input,
                    input_hash: format!("hash-{operation}"),
                    input_schema_version: 1,
                    target: target.target_key().canonical_name(),
                    config_version: target.provider_config_version.clone(),
                    workload_type: target.workload_type.clone(),
                    provider: target.provider.clone(),
                    adapter: target.adapter.clone(),
                    model: target.model.clone(),
                    provider_config_version: target.provider_config_version.clone(),
                    provider_config_digest: target.digest().into(),
                    pricing_snapshot: serde_json::to_value(&snapshot).unwrap(),
                    pricing_schema_version: i64::from(snapshot.schema_version),
                    execution_scope: None,
                    created_at: "now".into(),
                })
                .unwrap()
        };
        let delivered = create("async-ok", "a lighthouse");
        let lost = create("async-lost", "a storm");
        let root = tempdir().unwrap();
        let artifacts = ArtifactService::new(
            repository.clone(),
            LocalFsStorage::new(root.path()),
            ArtifactLimits::default(),
        );
        let hubu = Arc::new(Hubu::default());
        let runner = provider_execution_runner(
            repository.clone(),
            hubu.clone(),
            artifacts.clone(),
            providers,
            Arc::new(Secrets),
            || "now".into(),
        );
        for _ in 0..2 {
            assert_eq!(
                runner.run_execution(&delivered.execution_id, None).unwrap(),
                "succeeded"
            );
            assert_eq!(
                runner.run_execution(&lost.execution_id, None).unwrap(),
                "reconciliation_required"
            );
        }
        // One submission per execution and one poll for the accepted job,
        // however often either execution is replayed.
        assert_eq!(
            transport.posts.lock().unwrap().as_slice(),
            ["a lighthouse", "a storm"]
        );
        assert_eq!(
            transport.polls.lock().unwrap().as_slice(),
            ["https://api.us.async-image.test/v1/get_result?id=job-1"]
        );
        assert_eq!(
            repository
                .get_provider_attempt_for_execution(&delivered.execution_id)
                .unwrap()
                .provider_request_id
                .as_deref(),
            Some("req-ok")
        );
        // 0.5¢ per request + 3¢ per image, settled exactly once.
        assert_eq!(hubu.settlements.lock().unwrap().as_slice(), [35_000]);
        // One fresh proof before resolving the key, another before the
        // status GET and a third before the artifact download.
        assert_eq!(hubu.reads.load(Ordering::SeqCst), 3);
        assert_eq!(
            repository
                .get_receipt_for_execution(&delivered.execution_id)
                .unwrap()
                .settlement_units,
            35_000
        );
        assert_eq!(
            artifacts
                .list_for_account(&delivered.execution_id, "account")
                .unwrap()
                .len(),
            1
        );
        assert!(artifacts
            .list_for_account(&lost.execution_id, "account")
            .unwrap()
            .is_empty());

        let inline = create("async-inline", "instant");
        assert_eq!(
            runner.run_execution(&inline.execution_id, None).unwrap(),
            "succeeded"
        );
        // Initial claim validation, the POST, and the inline download each
        // check the current submission grant. No checkpoint was created.
        assert_eq!(hubu.inline_checks.load(Ordering::SeqCst), 3);
        assert_eq!(hubu.reads.load(Ordering::SeqCst), 3);
        assert_eq!(transport.polls.lock().unwrap().len(), 1);
    }

    #[test]
    fn mixed_provider_dispatch_recovers_legacy_flux_dimensions_and_is_replay_safe() {
        use crate::{
            artifact::{ArtifactLimits, LocalFsStorage},
            execution::{CreateExecutionParams, HubuTokenReference},
            provider::contract::{
                AdapterCapabilities, AdapterOutcome, NormalizedArtifact, NormalizedUsage,
                ProviderAdapter, ProviderFailure, ProviderPhase,
            },
            secrets::{ProviderSecret, SecretError, SecretReference},
        };
        use image::{DynamicImage, ImageFormat, RgbaImage};
        use serde_json::json;
        use std::{
            collections::BTreeMap,
            io::Cursor,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Mutex,
            },
        };
        use tempfile::tempdir;

        #[derive(Default)]
        struct Secrets(Mutex<Vec<(String, String)>>);
        impl SecretProvider for Secrets {
            fn resolve(&self, reference: &SecretReference) -> Result<ProviderSecret, SecretError> {
                self.0.lock().unwrap().push((
                    reference.service().to_owned(),
                    reference.account().to_owned(),
                ));
                Ok(crate::secrets::secret_for_test("mixed-provider-secret"))
            }
        }

        #[derive(Default)]
        struct Calls {
            counts: Mutex<BTreeMap<String, usize>>,
            flux_keys: Mutex<Vec<Option<String>>>,
        }
        struct Adapter {
            id: &'static str,
            ambiguous: bool,
            calls: Arc<Calls>,
            png: Vec<u8>,
        }
        impl ProviderAdapter for Adapter {
            fn adapter_id(&self) -> &str {
                self.id
            }
            fn capabilities(&self) -> AdapterCapabilities {
                AdapterCapabilities {
                    vendor_enforced_idempotency: false,
                }
            }
            fn invoke(
                &self,
                request: &NormalizedRequest,
                input: &serde_json::Value,
                _: &ProviderSecret,
                key: Option<&str>,
            ) -> Result<AdapterOutcome, ProviderFailure> {
                *self
                    .calls
                    .counts
                    .lock()
                    .unwrap()
                    .entry(self.id.into())
                    .or_default() += 1;
                if self.id == "flux2_api" {
                    assert_eq!(
                        request.output_dimensions,
                        Some(crate::provider_contract::OutputDimensions {
                            width: 1024,
                            height: 1024,
                        })
                    );
                    assert_eq!(input["options"]["width"], 1024);
                    assert_eq!(input["options"]["height"], 1024);
                    self.calls
                        .flux_keys
                        .lock()
                        .unwrap()
                        .push(key.map(str::to_owned));
                }
                if self.ambiguous {
                    return Err(ProviderFailure::reconcile(
                        "timeout_unknown_outcome",
                        ProviderPhase::Processing,
                    ));
                }
                Ok(AdapterOutcome {
                    billing_failure: None,
                    provider_request_id: Some(format!("{}-request", self.id)),
                    provider_operation_id: None,
                    usage: Some(NormalizedUsage {
                        images: Some(1),
                        input_tokens: None,
                        output_tokens: None,
                        ..Default::default()
                    }),
                    actual_vendor_cost: None,
                    artifacts: vec![NormalizedArtifact {
                        media_type: "image/png".into(),
                        bytes: self.png.clone(),
                    }],
                })
            }
        }

        #[derive(Default)]
        struct Hubu(AtomicUsize);
        impl HubuActivities for Hubu {
            fn preflight(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn claim(&self, _: &Execution) -> Result<String, WorkflowActivityError> {
                Ok("claim".into())
            }
            fn validate_claim(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
            fn settle(
                &self,
                _: &Execution,
                _: &str,
                _: i64,
            ) -> Result<String, WorkflowActivityError> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                Ok(format!("settlement-{n}"))
            }
            fn release(&self, _: &Execution) -> Result<(), WorkflowActivityError> {
                Ok(())
            }
        }

        let flux_pack = crate::provider::verified_packs::verified_packs()
            .into_iter()
            .find(|pack| pack.pack_id() == "bfl-flux-2")
            .unwrap();
        let flux_target = flux_pack
            .provider_configs(&SecretReference::new("gongbu.flux", "flux").unwrap())
            .remove(0);
        let targets: ProviderTargetConfig = serde_json::from_value(json!({
            "schema_version": 2,
            "provider_configs": [
                {"provider_config_version":"sync-v1","workload_type":"image_generation","provider":"sync-example","adapter":"sync_example","model":"image-v1","secret_service":"gongbu.sync","secret_account":"sync","active":true,"execution_enabled":true,"settings":{"type":"fixture"}},
                {"provider_config_version":"example-v1","workload_type":"image_generation","provider":"example","adapter":"fixture","model":"image-v1","secret_service":"gongbu.example","secret_account":"example","active":true,"execution_enabled":true,"settings":{"type":"fixture"}},
                flux_target
            ]
        })).unwrap();
        let mut rules = vec![
            json!({"rule_id":"sync-fixture","provider":"sync-example","model":"image-v1","currency":"USD","components":[{"unit":"image","rate_numerator_minor":25,"rate_denominator":1}]}),
            json!({"rule_id":"ambiguous-fixture","provider":"example","model":"image-v1","currency":"USD","components":[{"unit":"image","rate_numerator_minor":30,"rate_denominator":1}]}),
        ];
        rules.extend(
            flux_pack
                .pricing_rules()
                .into_iter()
                .map(|rule| serde_json::to_value(rule).unwrap()),
        );
        let pricing = PricingCatalog::from_json(
            &serde_json::to_vec(
                &json!({"schema_version":2,"catalog_version":"mixed-v2","rules":rules}),
            )
            .unwrap(),
        )
        .unwrap();
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::new(1, 1))
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let calls = Arc::new(Calls::default());
        let mut registry = ProviderRegistry::new();
        // FLUX binds through its verified pack; the async engine here is the
        // same counting fixture adapter as the other providers.
        registry.register_pack(flux_pack.clone());
        let flux_calls = calls.clone();
        let flux_png = png.clone();
        registry.register_pack_engine(crate::provider::pack::Archetype::AsyncPoll, move |_, _| {
            Ok(Arc::new(Adapter {
                id: "flux2_api",
                ambiguous: false,
                calls: flux_calls.clone(),
                png: flux_png.clone(),
            }))
        });
        for (provider, id, ambiguous) in [
            ("sync-example", "sync_example", false),
            ("example", "fixture", true),
        ] {
            let calls = calls.clone();
            let png = png.clone();
            registry.register(provider, id, move |_| {
                Ok(Arc::new(Adapter {
                    id,
                    ambiguous,
                    calls: calls.clone(),
                    png: png.clone(),
                }))
            });
        }
        let providers =
            ValidatedProviderCatalog::bind(targets.clone(), pricing.clone(), &registry).unwrap();
        let repository = Repository::in_memory().unwrap();
        let create = |provider: &str, adapter: &str, model: &str, version: &str, amount: i64| {
            let target = targets
                .resolve("image_generation", provider, adapter, model)
                .unwrap();
            let is_flux = provider == "flux";
            let request = NormalizedRequest::new(provider, model)
                .with_quantity("image_count", Some(1))
                .with_selector("image_size", is_flux.then(|| "1k".into()))
                .with_output_dimensions(is_flux.then_some(
                    crate::provider_contract::OutputDimensions {
                        width: 1024,
                        height: 1024,
                    },
                ));
            let snapshot = pricing
                .snapshot_for_target(&target.target_key(), &request)
                .unwrap();
            let mut pricing_snapshot = serde_json::to_value(&snapshot).unwrap();
            if is_flux {
                // Pre-HUB-168 schema-v2 rows froze the selector and caller input,
                // but did not yet copy exact dimensions into the pricing snapshot.
                pricing_snapshot
                    .as_object_mut()
                    .unwrap()
                    .remove("output_dimensions");
            }
            repository
                .create_execution(&CreateExecutionParams {
                    account_id: "account".into(),
                    operation_key: format!("mixed-{provider}"),
                    hubu_authorization_id: format!("token-{provider}"),
                    hubu_claim_id: Some(format!("claim-{provider}")),
                    hubu_token_reference: HubuTokenReference::new(format!("token-{provider}"))
                        .unwrap(),
                    authorized_units: amount * 10_000,
                    authorization_currency: "USD".into(),
                    normalized_input: if is_flux {
                        json!({"prompt":"draw a cat","image_count":1,"image_size":"1k"})
                    } else {
                        json!({"prompt":"draw a cat","image_count":1})
                    },
                    input_hash: format!("hash-{provider}"),
                    input_schema_version: 1,
                    target: target.target_key().canonical_name(),
                    config_version: version.into(),
                    workload_type: "image_generation".into(),
                    provider: provider.into(),
                    adapter: adapter.into(),
                    model: model.into(),
                    provider_config_version: version.into(),
                    provider_config_digest: target.digest().into(),
                    pricing_snapshot,
                    pricing_schema_version: i64::from(snapshot.schema_version),
                    execution_scope: None,
                    created_at: "now".into(),
                })
                .unwrap()
        };
        let sync = create("sync-example", "sync_example", "image-v1", "sync-v1", 25);
        let ambiguous = create("example", "fixture", "image-v1", "example-v1", 30);
        let flux = create(
            "flux",
            "flux2_api",
            "flux-2-pro",
            "hubu-flux-2-pro-t2i-2026-08-28-v1",
            3,
        );
        let root = tempdir().unwrap();
        let artifacts = ArtifactService::new(
            repository.clone(),
            LocalFsStorage::new(root.path()),
            ArtifactLimits::default(),
        );
        let hubu = Arc::new(Hubu::default());
        let secrets = Arc::new(Secrets::default());
        let runner = provider_execution_runner(
            repository.clone(),
            hubu.clone(),
            artifacts.clone(),
            providers,
            secrets.clone(),
            || "now".into(),
        );

        assert_eq!(
            runner.run_execution(&sync.execution_id, None).unwrap(),
            "succeeded"
        );
        assert_eq!(
            runner.run_execution(&ambiguous.execution_id, None).unwrap(),
            "reconciliation_required"
        );
        assert_eq!(
            runner.run_execution(&flux.execution_id, None).unwrap(),
            "succeeded"
        );
        assert_eq!(
            runner.run_execution(&sync.execution_id, None).unwrap(),
            "succeeded"
        );
        assert_eq!(
            runner.run_execution(&ambiguous.execution_id, None).unwrap(),
            "reconciliation_required"
        );
        assert_eq!(
            runner.run_execution(&flux.execution_id, None).unwrap(),
            "succeeded"
        );

        let counts = calls.counts.lock().unwrap();
        assert_eq!(counts.get("sync_example"), Some(&1));
        assert_eq!(counts.get("fixture"), Some(&1));
        assert_eq!(counts.get("flux2_api"), Some(&1));
        drop(counts);
        // Pack targets never send a vendor idempotency key: the engines refuse
        // one, because they never retry a provider mutation.
        assert_eq!(calls.flux_keys.lock().unwrap().as_slice(), &[None]);
        assert_eq!(hubu.0.load(Ordering::SeqCst), 2);
        let resolved = secrets.0.lock().unwrap();
        for expected in [
            ("gongbu.sync", "sync"),
            ("gongbu.example", "example"),
            ("gongbu.flux", "flux"),
        ] {
            assert_eq!(
                resolved
                    .iter()
                    .filter(|reference| { reference.0 == expected.0 && reference.1 == expected.1 })
                    .count(),
                1
            );
        }
        assert_eq!(resolved.len(), 3);
        drop(resolved);
        assert_eq!(
            artifacts
                .list_for_account(&sync.execution_id, "account")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            artifacts
                .list_for_account(&flux.execution_id, "account")
                .unwrap()
                .len(),
            1
        );
        assert!(artifacts
            .list_for_account(&ambiguous.execution_id, "account")
            .unwrap()
            .is_empty());
        let sync_attempt = repository
            .get_provider_attempt_for_execution(&sync.execution_id)
            .unwrap();
        let flux_attempt = repository
            .get_provider_attempt_for_execution(&flux.execution_id)
            .unwrap();
        assert_eq!(sync_attempt.provider, "sync-example");
        assert_eq!(flux_attempt.provider, "flux");
        assert_ne!(
            sync_attempt.provider_attempt_id,
            flux_attempt.provider_attempt_id
        );
        assert_ne!(
            repository
                .get_execution(&sync.execution_id)
                .unwrap()
                .provider_config_digest,
            repository
                .get_execution(&flux.execution_id)
                .unwrap()
                .provider_config_digest
        );
        assert_eq!(
            repository
                .get_receipt_for_execution(&sync.execution_id)
                .unwrap()
                .settlement_units,
            25_0000
        );
        assert_eq!(
            repository
                .get_receipt_for_execution(&flux.execution_id)
                .unwrap()
                .settlement_units,
            3_0000
        );
        let recovered_legacy_flux = repository.get_execution(&flux.execution_id).unwrap();
        assert!(recovered_legacy_flux
            .normalized_input
            .get("options")
            .is_none());
        assert!(recovered_legacy_flux
            .pricing_snapshot
            .get("output_dimensions")
            .is_none());
    }

    #[test]
    fn typed_spend_disposition_controls_release_independently_of_evidence() {
        use crate::provider_contract::{ProviderFailure, ProviderPhase};
        for code in [
            "timeout_unknown_outcome",
            "provider_failure",
            "malformed_response",
            "missing_image",
            "artifact_policy_failure",
        ] {
            assert_eq!(
                map_provider_failure(ProviderFailure::reconcile(code, ProviderPhase::Processing)),
                WorkflowActivityError::Ambiguous(code.into())
            );
        }
        assert_eq!(
            map_provider_failure(
                ProviderFailure::release("provider_rejected", ProviderPhase::Submission,)
                    .with_evidence(Some("request-1".into()), None)
            ),
            WorkflowActivityError::ProvenWithEvidence {
                submission_diagnostic: None,
                code: "provider_rejected".into(),
                request_id: Some("request-1".into()),
                operation_id: None,
            }
        );
        assert_eq!(
            map_provider_failure(ProviderFailure::release(
                "provider_rejected_http_401",
                ProviderPhase::Submission,
            )),
            WorkflowActivityError::Proven("provider_rejected_http_401".into())
        );
        assert_eq!(
            map_provider_failure(ProviderFailure::release(
                "provider_pre_send_failure",
                ProviderPhase::PreSend,
            )),
            WorkflowActivityError::Proven("provider_pre_send_failure".into())
        );

        let invalid_success = AdapterOutcome {
            billing_failure: None,
            usage: Some(Default::default()),
            actual_vendor_cost: Some(crate::provider_contract::ActualVendorCost {
                amount: 10,
                scale: 19,
                currency: "USD".into(),
            }),
            provider_request_id: Some("request-2".into()),
            provider_operation_id: Some("operation-2".into()),
            artifacts: vec![crate::provider_contract::NormalizedArtifact {
                media_type: "image/png".into(),
                bytes: vec![1],
            }],
        };
        assert!(matches!(
            normalize_provider_success(invalid_success),
            Err(WorkflowActivityError::Ambiguous(code)) if code == "invalid_provider_success"
        ));
    }

    #[test]
    fn invalid_async_submission_evidence_is_discarded_and_local_poll_failures_reconcile() {
        let unsafe_submission = AdapterSubmission::Pending(AsyncProviderOperation {
            provider_request_id: Some("https://storage.invalid/raw?signature=secret".into()),
            provider_operation_id: "https://provider.invalid/operation/1".into(),
            polling_host: "api.bfl.ai".into(),
            polling_recovery: None,
            deadline_unix_ms: 1_800_000_000_000,
        });
        assert!(matches!(
            normalize_provider_submission(unsafe_submission),
            Err(WorkflowActivityError::Ambiguous(code)) if code == "invalid_provider_operation"
        ));

        let checkpoint = AsyncProviderOperation {
            provider_request_id: Some("request-170".into()),
            provider_operation_id: "operation-170".into(),
            polling_host: "api.bfl.ai".into(),
            polling_recovery: None,
            deadline_unix_ms: 1_800_000_000_000,
        };
        assert_eq!(
            reconcile_local_poll_failure(
                WorkflowActivityError::Proven("provider_key_missing".into()),
                &checkpoint,
            ),
            WorkflowActivityError::AmbiguousWithEvidence {
                code: "provider_key_missing".into(),
                request_id: Some("request-170".into()),
                operation_id: Some("operation-170".into()),
            }
        );
    }
}
