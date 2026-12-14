//! Managed custody harness. The validated live contract supplies only its
//! synthetic vault reference. No installed URL or adapter survives this step.
use super::{invalid, local_fixture, BoxError, ProviderMode, ServerConfig};
use crate::{
    provider::{
        contract::PricingCatalog,
        http_kernel::{read_json_bounded, ArtifactDownloadPolicy, InvocationDeadline},
        pack::{Archetype, ArtifactFetchError, Pack},
        pack_sync::{SyncFixedEngine, SyncTransport, TransportFailure, TransportResponse},
        registry::{ProviderRegistry, ValidatedProviderCatalog},
    },
    secrets::SecretReference,
};
use reqwest::{blocking::Client, redirect::Policy, Url};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

pub const CUSTODY_ENDPOINT: &str = "http://127.0.0.1:47183/v1beta/interactions";

pub(super) fn catalog(
    config: &ServerConfig,
    installed: ValidatedProviderCatalog,
) -> Result<ValidatedProviderCatalog, BoxError> {
    if config.providers.mode != ProviderMode::Live || local_fixture() {
        return Err(invalid("custody proof requires the live vault").into());
    }
    let mut targets = installed.targets().revisions();
    let target = targets
        .next()
        .ok_or_else(|| invalid("missing custody target"))?;
    let secret = target.secret_reference()?;
    if targets.next().is_some()
        || !target.is_execution_enabled()
        || secret != SecretReference::new("hubu.vault.staging.fixture", "fixture")?
    {
        return Err(invalid("custody proof requires one synthetic reference").into());
    }
    bind(&secret, config.artifacts.limits().max_encoded_bytes)
}

fn bind(secret: &SecretReference, limit: u64) -> Result<ValidatedProviderCatalog, BoxError> {
    let pack = Pack::from_toml_str(include_str!("../../../../break-hubu/gongbu/sync.toml"))?;
    let targets = serde_json::from_value(json!({
        "schema_version": 2, "provider_configs": pack.provider_configs(secret)
    }))?;
    let pricing = PricingCatalog::from_json(&serde_json::to_vec(&json!({
        "schema_version": 2, "catalog_version": "custody-proof", "rules": pack.pricing_rules()
    }))?)?;
    let mut registry = ProviderRegistry::new();
    registry.register_pack(pack);
    registry.register_pack_engine(Archetype::SyncFixed, move |target, pack| {
        Ok(Arc::new(SyncFixedEngine::new(
            pack.clone(),
            &target.model,
            Loopback,
            limit,
        )?))
    });
    Ok(ValidatedProviderCatalog::bind(targets, pricing, &registry)?)
}

struct Loopback;

impl SyncTransport for Loopback {
    fn post_json(
        &self,
        url: &Url,
        auth: (&str, &str),
        _: &BTreeMap<String, String>,
        body: &Value,
        timeout: Duration,
    ) -> Result<TransportResponse, TransportFailure> {
        if url.as_str() != "https://api.inline-image.test/v1beta/interactions"
            || auth.0 != "x-goog-api-key"
            || !auth
                .1
                .strip_prefix("synthetic-provider-")
                .is_some_and(|s| s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(TransportFailure::BeforeSend);
        }
        let unknown = |_| TransportFailure::UnknownOutcome { request_id: None };
        let mut response = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .build()
            .map_err(|_| TransportFailure::BeforeSend)?
            .post(CUSTODY_ENDPOINT)
            .timeout(timeout)
            .header(auth.0, auth.1)
            .json(body)
            .send()
            .map_err(unknown)?;
        Ok(TransportResponse {
            status: response.status().as_u16(),
            headers: response
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    Some((name.to_string(), value.to_str().ok()?.to_owned()))
                })
                .collect(),
            body: read_json_bounded(&mut response, 64 * 1024)
                .map_err(|_| TransportFailure::UnknownOutcome { request_id: None })?,
        })
    }

    fn download(
        &self,
        _: &Url,
        _: &ArtifactDownloadPolicy,
        _: InvocationDeadline,
    ) -> Result<Vec<u8>, ArtifactFetchError> {
        Err(ArtifactFetchError::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_mock_pack_bound_to_installed_vault_reference() {
        let secret = SecretReference::new("hubu.vault.staging.fixture", "fixture").unwrap();
        let catalog = bind(&secret, 1024).unwrap();
        let targets = catalog.targets().revisions().collect::<Vec<_>>();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].provider, "local-mock");
        assert_eq!(targets[0].secret_reference().unwrap(), secret);
    }

    #[test]
    fn refuses_other_urls_headers_and_non_test_keys_before_send() {
        let key = format!("synthetic-provider-{}", "a".repeat(36));
        let allowed = "https://api.inline-image.test/v1beta/interactions";
        for (url, name, value) in [
            ("https://example.com/", "x-goog-api-key", key.as_str()),
            (allowed, "x-key", &key),
            (allowed, "x-goog-api-key", "other"),
        ] {
            assert_eq!(
                Loopback.post_json(
                    &url.parse().unwrap(),
                    (name, value),
                    &BTreeMap::new(),
                    &Value::Null,
                    Duration::from_secs(1)
                ),
                Err(TransportFailure::BeforeSend)
            );
        }
    }
}
