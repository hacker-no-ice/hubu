//! Release proof launcher. Only the provider transport is substituted. The HTTP
//! application, Temporal worker, Hubu activities, pack engines and storage are real.
mod transport;

use axum::http::{header, HeaderMap};
use gongbu_api::{
    application::{self, ApplicationDependencies, AuthenticationError, Authenticator},
    artifact::{ArtifactLimits, ArtifactService, LocalFsStorage},
    execution::Repository,
    http::AuthenticatedCaller,
    hubu::{HubuClient, ProductionHubuActivities},
    provider::{
        contract::PricingCatalog,
        pack::{Archetype, Pack},
        pack_async::AsyncPollEngine,
        pack_sync::SyncFixedEngine,
        registry::{ProviderRegistry, ValidatedProviderCatalog},
    },
    redaction::Redactor,
    secrets::{SandboxFixtureSecrets, SecretReference},
    temporal::TemporalWorkerConfig,
};
use serde_json::json;
use std::{fs, path::Path, sync::Arc, time::Duration};
use temporalio_client::{Client, ClientOptions, Connection, ConnectionOptions};
use transport::Loopback;

type Error = Box<dyn std::error::Error + Send + Sync>;

struct Caller(String);
impl Authenticator for Caller {
    fn authenticate(
        &self,
        headers: &HeaderMap,
    ) -> Result<AuthenticatedCaller, AuthenticationError> {
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            == Some(&self.0)
        {
            Ok(AuthenticatedCaller::service_installation())
        } else {
            Err(AuthenticationError)
        }
    }
}

fn catalog(port: u16, limit: u64) -> Result<ValidatedProviderCatalog, Error> {
    let secret = SecretReference::new("hubu.sandbox.fixture", "deterministic-provider")?;
    let mut registry = ProviderRegistry::new();
    let mut targets = Vec::new();
    let mut rules = Vec::new();
    for source in [
        include_str!("../../../../break-hubu/gongbu/async.toml"),
        include_str!("../../../../break-hubu/gongbu/sync.toml"),
    ] {
        let pack = Pack::from_toml_str(source)?;
        targets.extend(pack.provider_configs(&secret));
        rules.extend(pack.pricing_rules());
        registry.register_pack(pack);
    }
    registry.register_pack_engine(Archetype::AsyncPoll, move |target, pack| {
        Ok(Arc::new(AsyncPollEngine::new(
            pack.clone(),
            &target.model,
            Loopback(port),
            limit,
        )?))
    });
    registry.register_pack_engine(Archetype::SyncFixed, move |target, pack| {
        Ok(Arc::new(SyncFixedEngine::new(
            pack.clone(),
            &target.model,
            Loopback(port),
            limit,
        )?))
    });
    let targets = serde_json::from_value(json!({"schema_version":2, "provider_configs":targets}))?;
    let pricing = PricingCatalog::from_json(&serde_json::to_vec(&json!({
        "schema_version":2, "catalog_version":"release-proof", "rules":rules
    }))?)?;
    Ok(ValidatedProviderCatalog::bind(targets, pricing, &registry)?)
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--version"] {
        println!(
            "{}",
            serde_json::to_string(&gongbu_build_info::build_info())?
        );
        return Ok(());
    }
    let [state, listen, temporal, hubu, provider] = args.as_slice() else {
        return Err("expected private state directory and four loopback ports".into());
    };
    let state = Path::new(state);
    let bootstrap = stack_bootstrap::Gongbu::from_stdin()?;
    let token = bootstrap.executor_token();
    let caller = fs::read_to_string(state.join("gongbu.token"))?;
    let limits = ArtifactLimits::default();
    let providers = catalog(provider.parse()?, limits.max_encoded_bytes)?;
    let repository = Repository::open(
        state.join("gongbu.sqlite"),
        Redactor::new([token.trim().as_bytes(), caller.trim().as_bytes()]),
    )?;
    let artifacts = ArtifactService::new(
        repository.clone(),
        LocalFsStorage::new(state.join("artifacts")),
        limits,
    );
    artifacts.preflight()?;
    let hubu = Arc::new(ProductionHubuActivities::new(
        HubuClient::new(format!("http://127.0.0.1:{}", hubu.parse::<u16>()?))
            .with_bootstrap(bootstrap),
        repository.clone(),
    ));
    let address: reqwest::Url = format!("http://127.0.0.1:{}", temporal.parse::<u16>()?).parse()?;
    let connection = Connection::connect(ConnectionOptions::new(address).build()).await?;
    let dependencies = ApplicationDependencies {
        repository,
        artifacts,
        providers,
        hubu: hubu.clone(),
        hubu_authorizations: hubu,
        secrets: Arc::new(SandboxFixtureSecrets),
        provider_activities: None,
        artifact_activities: None,
        temporal_runtime: Arc::new(temporalio_sdk::Runtime::new_assume_tokio(
            Default::default(),
        )?),
        temporal_client: Client::new(connection, ClientOptions::new("default".to_owned()).build())?,
        temporal_worker: TemporalWorkerConfig::default(),
        temporal_namespace: "default".into(),
        temporal_startup_timeout: Duration::from_secs(30),
        dependency_check_interval: Duration::from_secs(5),
        dependency_failure_grace: application::DEPENDENCY_FAILURE_GRACE,
        maximum_spend_minor: 3,
        dependency_checker: None,
        worker_drain_timeout: Duration::from_secs(5),
        authenticator: Arc::new(Caller(format!("Bearer {}", caller.trim()))),
        now: Arc::new(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        reference_images: None,
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", listen.parse::<u16>()?)).await?;
    application::serve(listener, dependencies, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    Ok(())
}
