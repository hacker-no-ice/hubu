//! Route pack URLs to one numeric loopback address. Never forward credentials,
//! honor proxies, resolve the pack host, or follow a redirect.
use gongbu_api::provider::{
    http_kernel::{read_bounded, ArtifactDownloadPolicy, InvocationDeadline},
    pack::ArtifactFetchError,
    pack_sync::{SyncTransport, TransportFailure, TransportResponse},
};
use reqwest::{blocking::Client, Method, Url};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

pub struct Loopback(pub u16);

impl Loopback {
    fn request(
        &self,
        method: Method,
        url: &Url,
        timeout: Duration,
    ) -> reqwest::Result<reqwest::blocking::RequestBuilder> {
        let mut local = Url::parse("http://127.0.0.1").unwrap();
        local.set_port(Some(self.0)).unwrap();
        local.set_path(url.path());
        local.set_query(url.query());
        Ok(Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?
            .request(method, local)
            .timeout(timeout))
    }

    fn json(
        &self,
        method: Method,
        url: &Url,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<TransportResponse, TransportFailure> {
        let request = self
            .request(method, url, timeout)
            .map_err(|_| TransportFailure::BeforeSend)?;
        let mut response = match body {
            Some(body) => request.json(body),
            None => request,
        }
        .send()
        .map_err(|_| TransportFailure::UnknownOutcome { request_id: None })?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let bytes = read_bounded(&mut response, 64 * 1024)
            .map_err(|_| TransportFailure::UnknownOutcome { request_id: None })?;
        Ok(TransportResponse {
            status,
            headers,
            body: serde_json::from_slice(&bytes)
                .map_err(|_| TransportFailure::UnknownOutcome { request_id: None })?,
        })
    }
}

impl SyncTransport for Loopback {
    fn post_json(
        &self,
        url: &Url,
        _: (&str, &str),
        _: &BTreeMap<String, String>,
        body: &Value,
        timeout: Duration,
    ) -> Result<TransportResponse, TransportFailure> {
        self.json(Method::POST, url, Some(body), timeout)
    }
    fn get_json(
        &self,
        url: &Url,
        _: (&str, &str),
        _: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<TransportResponse, TransportFailure> {
        self.json(Method::GET, url, None, timeout)
    }
    fn download(
        &self,
        url: &Url,
        policy: &ArtifactDownloadPolicy,
        deadline: InvocationDeadline,
    ) -> Result<Vec<u8>, ArtifactFetchError> {
        let failed = |_| ArtifactFetchError::Failed;
        policy.validate_url(url).map_err(failed)?;
        let timeout = deadline.remaining().map_err(failed)?;
        let mut response = self
            .request(Method::GET, url, timeout)
            .and_then(|r| r.send())
            .and_then(|r| r.error_for_status())
            .map_err(|_| ArtifactFetchError::Failed)?;
        read_bounded(&mut response, policy.max_bytes()).map_err(failed)
    }
}
