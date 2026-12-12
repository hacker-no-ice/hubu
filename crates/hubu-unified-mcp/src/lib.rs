//! Unified MCP server for the separate Hubu and Gongbu services.
//!
//! This crate deliberately has no dependency on either backend's domain or
//! server crate. Backend clients hold independent endpoints, credentials, HTTP
//! clients, and failure boundaries. Both approved domain catalogs route through
//! public, versioned adapter contracts without importing backend implementation
//! crates.

mod artifact_save;
mod gallery;
mod gongbu;
pub use artifact_save::run_artifact_from_env;
pub use gallery::run_gallery_from_env;
mod governed_execution;
mod hubu;
mod resume_operation;

use std::{
    env, fmt,
    io::{self, BufRead, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reqwest::{
    blocking::Client,
    header::{self, HeaderMap, HeaderValue},
    Url,
};
use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;

mod agent_credential;
mod capability;
mod credential;
mod diagnostics;
mod meta_shape;
mod notification;
mod operation_registry;
mod operation_worker;
mod probe;
mod stdio;

use capability::{capabilities_value, CapabilitySnapshot};
use diagnostics::{backend_error_response, tool_availability, ToolRejection};
use notification::TransitionState;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub const UNIFIED_CONTRACT_VERSION: &str = "hubu-gongbu-mcp-v1";
pub const EXECUTOR_CONTRACT_VERSION: &str = "hubu-spend-executor-v5";
pub const HUBU_ROUTING_CONTRACT_VERSION: &str = "hubu-mcp-routing-v1";
pub const ROUTING_REVISION: u32 = 19;

const HUBU_ENDPOINT_ENV: &str = "HUBU_UNIFIED_HUBU_ENDPOINT";
const HUBU_TOKEN_ENV: &str = "HUBU_UNIFIED_HUBU_BEARER_TOKEN";
const HUBU_TOKEN_FILE_ENV: &str = "HUBU_UNIFIED_HUBU_BEARER_TOKEN_FILE";
const GONGBU_ENDPOINT_ENV: &str = "HUBU_UNIFIED_GONGBU_ENDPOINT";
const GONGBU_TOKEN_ENV: &str = "HUBU_UNIFIED_GONGBU_BEARER_TOKEN";
const GONGBU_TOKEN_FILE_ENV: &str = "HUBU_UNIFIED_GONGBU_BEARER_TOKEN_FILE";
const CAPABILITY_POLL_INTERVAL_ENV: &str = "HUBU_UNIFIED_CAPABILITY_POLL_INTERVAL_MS";
const OPERATION_TICK_ENV: &str = "HUBU_UNIFIED_OPERATION_TICK_MS";
const GOVERNED_EXECUTION_WAIT_ENV: &str = "HUBU_UNIFIED_GOVERNED_EXECUTION_WAIT_MS";
const OPERATION_STATE_PATH_ENV: &str = "HUBU_UNIFIED_OPERATION_STATE_PATH";
const OPERATION_KEY_DB_ENV: &str = "HUBU_UNIFIED_OPERATION_KEY_DB";
const SAVE_FOLDERS_FILE_ENV: &str = "HUBU_UNIFIED_SAVE_FOLDERS_FILE";
const APPROVAL_PORTAL_ADDR_ENV: &str = "HUBU_UNIFIED_APPROVAL_PORTAL_ADDR";
const DEFAULT_APPROVAL_PORTAL_ADDR: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8790));
const META_SHAPE_DIAGNOSTICS_ENV: &str = "HUBU_UNIFIED_META_SHAPE_DIAGNOSTICS";
const TRUST_CLIENT_APPROVAL_ENV: &str = "HUBU_MCP_TRUST_CLIENT_APPROVAL";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_CAPABILITY_POLL_INTERVAL: Duration = Duration::from_secs(30);
const DEFAULT_OPERATION_TICK: Duration = Duration::from_secs(1);
const DEFAULT_GOVERNED_EXECUTION_WAIT: Duration = Duration::from_secs(45);
const MIN_CAPABILITY_POLL_INTERVAL_MS: u64 = 10;
const MAX_CAPABILITY_POLL_INTERVAL_MS: u64 = 60_000;
const MIN_OPERATION_TICK_MS: u64 = 10;
const MAX_OPERATION_TICK_MS: u64 = 1_000;
const MIN_GOVERNED_EXECUTION_WAIT_MS: u64 = 10;
const MAX_GOVERNED_EXECUTION_WAIT_MS: u64 = 45_000;
const MAX_CAPABILITY_FAILURE_BACKOFF: Duration = Duration::from_secs(5 * 60);

const DOMAIN_TOOLS: &[(&str, BackendOwner)] = &[
    ("gongbu_create_execution", BackendOwner::Gongbu),
    ("gongbu_get_artifact", BackendOwner::Gongbu),
    ("gongbu_get_execution", BackendOwner::Gongbu),
    ("gongbu_list_artifacts", BackendOwner::Gongbu),
    ("gongbu_list_execution_targets", BackendOwner::Gongbu),
    ("gongbu_list_reference_images", BackendOwner::Gongbu),
    ("hubu_authorize_spend", BackendOwner::Hubu),
    ("hubu_get_spend_approval", BackendOwner::Hubu),
    ("hubu_get_authorization_record", BackendOwner::Hubu),
    ("hubu_list_agents", BackendOwner::Hubu),
    ("hubu_list_budgets", BackendOwner::Hubu),
    ("hubu_list_ledger", BackendOwner::Hubu),
    ("hubu_list_authorization_records", BackendOwner::Hubu),
    ("hubu_prompt_spend_approval", BackendOwner::Hubu),
    ("hubu_register_agent", BackendOwner::Hubu),
    ("hubu_registration_guidance", BackendOwner::Hubu),
    ("hubu_show_policy", BackendOwner::Hubu),
    ("hubu_submit_spend", BackendOwner::Hubu),
];

const REMOVED_OWNER_TOOLS: &[&str] = &[
    "hubu_apply_policy",
    "hubu_budget_history",
    "hubu_create_budget",
    "hubu_get_executor_claim",
    "hubu_get_governance_record",
    "hubu_governance_summary",
    "hubu_list_claims_requiring_reconciliation",
    "hubu_list_governance_records",
    "hubu_list_users",
    "hubu_policy_diff",
    "hubu_policy_history",
    "hubu_reconcile_vendor_billed_claim",
    "hubu_reconcile_vendor_did_not_bill_claim",
    "hubu_register_human",
    "hubu_resolve_spend_approval",
    "hubu_revoke_budget",
    "hubu_revoke_spending_target",
    "hubu_set_spending_target",
    "hubu_show_spending_targets",
    "hubu_update_budget",
];

pub fn product_version() -> &'static str {
    option_env!("HUBU_PRODUCT_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub fn source_commit() -> &'static str {
    option_env!("HUBU_SOURCE_COMMIT").unwrap_or("unknown")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendOwner {
    Hubu,
    Gongbu,
}

impl BackendOwner {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Hubu => "hubu",
            Self::Gongbu => "gongbu",
        }
    }
}

#[derive(Clone)]
struct Secret(String);

impl Secret {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

#[derive(Clone, Debug)]
pub struct BackendConfig {
    owner: BackendOwner,
    endpoint: Url,
    bearer_token: Secret,
}

impl BackendConfig {
    pub fn new(
        owner: BackendOwner,
        endpoint: impl AsRef<str>,
        bearer_token: impl Into<String>,
    ) -> Result<Self, ConfigError> {
        let endpoint = validate_endpoint(owner, endpoint.as_ref())?;
        let bearer_token = bearer_token.into();
        if bearer_token.trim().is_empty() {
            return Err(ConfigError::MissingCredential(owner));
        }
        Ok(Self {
            owner,
            endpoint,
            bearer_token: Secret(bearer_token),
        })
    }

    pub fn owner(&self) -> BackendOwner {
        self.owner
    }

    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub hubu: Option<BackendConfig>,
    pub gongbu: Option<BackendConfig>,
    pub capability_poll_interval: Duration,
    pub operation_tick: Duration,
    pub governed_execution_wait: Duration,
    pub operation_state_path: Option<PathBuf>,
    pub preallocated_operation_key_path: Option<PathBuf>,
    /// Human-managed allowlist of artifact save folders (`hubu folders`).
    pub save_folders_path: Option<PathBuf>,
    /// Local admin portal listener used for review links in approval responses.
    pub approval_portal_addr: SocketAddr,
    /// Emits sanitized `tools/call` metadata shapes to stderr for client
    /// identity compatibility diagnosis. Never changes admission.
    pub meta_shape_diagnostics: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hubu: None,
            gongbu: None,
            capability_poll_interval: DEFAULT_CAPABILITY_POLL_INTERVAL,
            operation_tick: DEFAULT_OPERATION_TICK,
            governed_execution_wait: DEFAULT_GOVERNED_EXECUTION_WAIT,
            operation_state_path: None,
            preallocated_operation_key_path: None,
            save_folders_path: None,
            approval_portal_addr: DEFAULT_APPROVAL_PORTAL_ADDR,
            meta_shape_diagnostics: false,
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        if env::var_os(TRUST_CLIENT_APPROVAL_ENV).is_some() {
            eprintln!("{TRUST_CLIENT_APPROVAL_ENV} is retired and ignored. Owner actions are done on the Hubu admin portal.");
        }
        let hubu_token =
            credential::from_env(BackendOwner::Hubu, HUBU_TOKEN_ENV, HUBU_TOKEN_FILE_ENV)?;
        let gongbu_token = credential::from_env(
            BackendOwner::Gongbu,
            GONGBU_TOKEN_ENV,
            GONGBU_TOKEN_FILE_ENV,
        )?;
        Self::from_lookup(|name| match name {
            HUBU_TOKEN_ENV => hubu_token.clone(),
            GONGBU_TOKEN_ENV => gongbu_token.clone(),
            _ => env::var(name).ok(),
        })
    }

    /// Like [`Config::from_env`], but the Hubu backend presents this agent's
    /// own credential. The ambient `HUBU_UNIFIED_HUBU_BEARER_TOKEN` and
    /// `_FILE` are never read: with no agent credential the Hubu backend is
    /// unconfigured, so a failed registration cannot fall back to a shared
    /// credential.
    pub fn from_env_with_agent_credential(
        agent_token: Option<String>,
    ) -> Result<Self, ConfigError> {
        if env::var_os(TRUST_CLIENT_APPROVAL_ENV).is_some() {
            eprintln!("{TRUST_CLIENT_APPROVAL_ENV} is retired and ignored. Owner actions are done on the Hubu admin portal.");
        }
        let gongbu_token = credential::from_env(
            BackendOwner::Gongbu,
            GONGBU_TOKEN_ENV,
            GONGBU_TOKEN_FILE_ENV,
        )?;
        Self::from_lookup(|name| match name {
            HUBU_TOKEN_ENV => agent_token.clone(),
            GONGBU_TOKEN_ENV => gongbu_token.clone(),
            _ => env::var(name).ok(),
        })
    }

    fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let operation_state_path = lookup(OPERATION_STATE_PATH_ENV)
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from);
        let preallocated_operation_key_path = lookup(OPERATION_KEY_DB_ENV)
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from);
        if preallocated_operation_key_path
            .as_deref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(ConfigError::InvalidOperationKeyDbPath);
        }
        let save_folders_path = lookup(SAVE_FOLDERS_FILE_ENV)
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from);
        if save_folders_path
            .as_deref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(ConfigError::InvalidSaveFoldersPath);
        }
        let approval_portal_addr = match lookup(APPROVAL_PORTAL_ADDR_ENV) {
            Some(address) => address
                .parse()
                .ok()
                .filter(is_approval_portal_addr)
                .ok_or(ConfigError::InvalidApprovalPortalAddr)?,
            None => DEFAULT_APPROVAL_PORTAL_ADDR,
        };
        Ok(Self {
            hubu: backend_from_values(
                BackendOwner::Hubu,
                lookup(HUBU_ENDPOINT_ENV),
                lookup(HUBU_TOKEN_ENV),
            )?,
            gongbu: backend_from_values(
                BackendOwner::Gongbu,
                lookup(GONGBU_ENDPOINT_ENV),
                lookup(GONGBU_TOKEN_ENV),
            )?,
            capability_poll_interval: poll_interval(lookup(CAPABILITY_POLL_INTERVAL_ENV))?,
            operation_tick: operation_tick(lookup(OPERATION_TICK_ENV))?,
            governed_execution_wait: governed_execution_wait(lookup(GOVERNED_EXECUTION_WAIT_ENV))?,
            operation_state_path,
            preallocated_operation_key_path,
            save_folders_path,
            approval_portal_addr,
            meta_shape_diagnostics: lookup(META_SHAPE_DIAGNOSTICS_ENV)
                .is_some_and(|value| env_flag_value(&value)),
        })
    }
}

fn governed_execution_wait(value: Option<String>) -> Result<Duration, ConfigError> {
    let Some(value) = value else {
        return Ok(DEFAULT_GOVERNED_EXECUTION_WAIT);
    };
    let milliseconds = value
        .parse::<u64>()
        .map_err(|_| ConfigError::InvalidGovernedExecutionWait)?;
    if !(MIN_GOVERNED_EXECUTION_WAIT_MS..=MAX_GOVERNED_EXECUTION_WAIT_MS).contains(&milliseconds) {
        return Err(ConfigError::InvalidGovernedExecutionWait);
    }
    Ok(Duration::from_millis(milliseconds))
}

fn operation_tick(value: Option<String>) -> Result<Duration, ConfigError> {
    let Some(value) = value else {
        return Ok(DEFAULT_OPERATION_TICK);
    };
    let milliseconds = value
        .parse::<u64>()
        .map_err(|_| ConfigError::InvalidOperationTick)?;
    if !(MIN_OPERATION_TICK_MS..=MAX_OPERATION_TICK_MS).contains(&milliseconds) {
        return Err(ConfigError::InvalidOperationTick);
    }
    Ok(Duration::from_millis(milliseconds))
}

fn poll_interval(value: Option<String>) -> Result<Duration, ConfigError> {
    let Some(value) = value else {
        return Ok(DEFAULT_CAPABILITY_POLL_INTERVAL);
    };
    let milliseconds = value
        .parse::<u64>()
        .map_err(|_| ConfigError::InvalidPollInterval)?;
    if !(MIN_CAPABILITY_POLL_INTERVAL_MS..=MAX_CAPABILITY_POLL_INTERVAL_MS).contains(&milliseconds)
    {
        return Err(ConfigError::InvalidPollInterval);
    }
    Ok(Duration::from_millis(milliseconds))
}

fn env_flag_value(value: &str) -> bool {
    matches!(value, "1" | "true" | "TRUE" | "yes" | "YES")
}

fn backend_from_values(
    owner: BackendOwner,
    endpoint: Option<String>,
    token: Option<String>,
) -> Result<Option<BackendConfig>, ConfigError> {
    let endpoint = endpoint.filter(|value| !value.trim().is_empty());
    let token = token.filter(|value| !value.trim().is_empty());
    match (endpoint, token) {
        (None, None) => Ok(None),
        // A partial pair is unconfigured rather than a process-wide startup
        // failure. This preserves the unrelated backend's failure domain.
        (None, Some(_)) | (Some(_), None) => Ok(None),
        (Some(endpoint), Some(token)) => BackendConfig::new(owner, endpoint, token).map(Some),
    }
}

fn validate_endpoint(owner: BackendOwner, endpoint: &str) -> Result<Url, ConfigError> {
    let mut url = Url::parse(endpoint).map_err(|_| ConfigError::InvalidEndpoint(owner))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.cannot_be_a_base()
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ConfigError::InvalidEndpoint(owner));
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("{0} backend endpoint is required when its credential is configured")]
    MissingEndpoint(BackendOwner),
    #[error("{0} backend credential is required when its endpoint is configured")]
    MissingCredential(BackendOwner),
    #[error("{0} backend credential file could not be read or was empty")]
    CredentialFile(BackendOwner),
    #[error(
        "{0} backend endpoint must be an HTTP(S) base URL without credentials, query, or fragment"
    )]
    InvalidEndpoint(BackendOwner),
    #[error("capability poll interval must be between 10 and 60000 milliseconds")]
    InvalidPollInterval,
    #[error("durable operation tick must be between 10 and 1000 milliseconds")]
    InvalidOperationTick,
    #[error("governed execution wait must be between 10 and 45000 milliseconds")]
    InvalidGovernedExecutionWait,
    #[error("preallocated operation key database path must be absolute")]
    InvalidOperationKeyDbPath,
    #[error("save folders file path must be absolute")]
    InvalidSaveFoldersPath,
    #[error("HUBU_UNIFIED_APPROVAL_PORTAL_ADDR must be a numeric loopback socket address with a nonzero port")]
    InvalidApprovalPortalAddr,
}

impl fmt::Display for BackendOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone)]
pub struct BackendClient {
    owner: BackendOwner,
    endpoint: Url,
    bearer_token: Secret,
    http: Client,
    /// Present only for a Hubu backend configured with a per-agent credential.
    agent_connection: Option<Arc<Mutex<hubu::AgentConnection>>>,
}

impl fmt::Debug for BackendClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BackendClient")
            .field("owner", &self.owner)
            .field("endpoint", &self.endpoint)
            .field("executor_contract", &EXECUTOR_CONTRACT_VERSION)
            .field("hubu_routing_contract", &HUBU_ROUTING_CONTRACT_VERSION)
            .finish_non_exhaustive()
    }
}

impl BackendClient {
    fn new(config: BackendConfig) -> Result<Self, ConfigError> {
        let mut headers = HeaderMap::new();
        let authorization =
            HeaderValue::from_str(&format!("Bearer {}", config.bearer_token.expose()))
                .map_err(|_| ConfigError::MissingCredential(config.owner))?;
        headers.insert(header::AUTHORIZATION, authorization);
        let http = Client::builder()
            .default_headers(headers)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| ConfigError::InvalidEndpoint(config.owner))?;
        use hubu_common::agent_credential::{parse_credential, CredentialKind};
        let bound_account = config.owner == BackendOwner::Hubu
            && parse_credential(config.bearer_token.expose())
                .is_some_and(|credential| credential.kind == CredentialKind::Agent);
        Ok(Self {
            owner: config.owner,
            endpoint: config.endpoint,
            agent_connection: bound_account.then(Default::default),
            bearer_token: config.bearer_token,
            http,
        })
    }

    pub fn owner(&self) -> BackendOwner {
        self.owner
    }

    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    pub fn contract_version(&self) -> &'static str {
        EXECUTOR_CONTRACT_VERSION
    }

    pub fn http_client(&self) -> &Client {
        &self.http
    }
}

/// Versioned boundary implemented by each independently configured backend.
///
/// Routing issues can extend this interface with contract requests without
/// importing either backend's domain or server crate.
pub trait BackendAdapter {
    fn owner(&self) -> BackendOwner;
    fn endpoint(&self) -> &Url;
    fn contract_version(&self) -> &'static str;
}

impl BackendAdapter for BackendClient {
    fn owner(&self) -> BackendOwner {
        self.owner()
    }

    fn endpoint(&self) -> &Url {
        self.endpoint()
    }

    fn contract_version(&self) -> &'static str {
        self.contract_version()
    }
}

#[derive(Clone, Debug)]
pub struct BackendClients {
    pub hubu: Option<BackendClient>,
    pub gongbu: Option<BackendClient>,
    hubu_probe_gate: Arc<probe::ProbeGate>,
    gongbu_probe_gate: Arc<probe::ProbeGate>,
}

impl BackendClients {
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        Ok(Self {
            hubu: config.hubu.map(BackendClient::new).transpose()?,
            gongbu: config.gongbu.map(BackendClient::new).transpose()?,
            hubu_probe_gate: Arc::new(probe::ProbeGate::default()),
            gongbu_probe_gate: Arc::new(probe::ProbeGate::default()),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Server {
    backends: BackendClients,
    snapshot: Arc<Mutex<CapabilitySnapshot>>,
    transition_state: Arc<TransitionState>,
    capability_poll_interval: Duration,
    operation_tick: Duration,
    governed_execution_wait: Duration,
    probe_timings: Arc<Mutex<ProbeTimings>>,
    probe_schedule_waker: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    operation_worker_waker: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    operation_registry: Arc<OperationRegistryCapability>,
    meta_shape_diagnostics: bool,
    save_folders_path: Option<PathBuf>,
    approval_portal_addr: SocketAddr,
    #[cfg(test)]
    use_capability_snapshot_for_test: bool,
}

#[derive(Debug)]
enum OperationRegistryCapability {
    Available(Mutex<operation_registry::OperationRegistry>),
    Unavailable { reason_code: &'static str },
}

#[derive(Clone, Copy, Debug)]
struct ProbeTimings {
    hubu: BackendProbeTiming,
    gongbu: BackendProbeTiming,
}

#[derive(Clone, Copy, Debug)]
struct BackendProbeTiming {
    next_probe_at: Instant,
    failure_streak: u32,
    jitter_state: u64,
}

impl BackendProbeTiming {
    fn new(now: Instant, base: Duration, failed: bool, jitter_seed: u64) -> Self {
        let mut timing = Self {
            next_probe_at: now,
            failure_streak: 0,
            jitter_state: jitter_seed.max(1),
        };
        timing.record_result(now, base, failed);
        timing
    }

    fn record_result(&mut self, now: Instant, base: Duration, failed: bool) {
        let multiplier = if failed {
            let multiplier = 1_u32 << self.failure_streak.min(31);
            self.failure_streak = self.failure_streak.saturating_add(1);
            multiplier
        } else {
            self.failure_streak = 0;
            1
        };
        let backed_off = base
            .saturating_mul(multiplier)
            .min(MAX_CAPABILITY_FAILURE_BACKOFF);
        let jitter_percent = 80 + self.next_jitter_value() % 41;
        let millis = backed_off
            .as_millis()
            .saturating_mul(u128::from(jitter_percent))
            / 100;
        let delay = Duration::from_millis(
            u64::try_from(millis.max(1))
                .unwrap_or(u64::MAX)
                .min(MAX_CAPABILITY_FAILURE_BACKOFF.as_millis() as u64),
        );
        self.next_probe_at = now + delay;
    }

    fn claim_if_due(&mut self, now: Instant, base: Duration) -> bool {
        if now < self.next_probe_at {
            return false;
        }
        self.next_probe_at = now + base;
        true
    }

    fn delay_from(self, now: Instant) -> Duration {
        self.next_probe_at.saturating_duration_since(now)
    }

    fn next_jitter_value(&mut self) -> u64 {
        self.jitter_state ^= self.jitter_state << 13;
        self.jitter_state ^= self.jitter_state >> 7;
        self.jitter_state ^= self.jitter_state << 17;
        self.jitter_state
    }
}

impl Server {
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        let approval_portal_addr = config.approval_portal_addr;
        if !is_approval_portal_addr(&approval_portal_addr) {
            return Err(ConfigError::InvalidApprovalPortalAddr);
        }
        let operation_registry = match config.operation_state_path.as_deref() {
            Some(path) if path == Path::new(":memory:") => {
                OperationRegistryCapability::Unavailable {
                    reason_code: "configuration_invalid",
                }
            }
            Some(path) => match operation_registry::OperationRegistry::open_with_preallocated_keys(
                path,
                config.preallocated_operation_key_path.as_deref(),
            ) {
                Ok(registry) => OperationRegistryCapability::Available(Mutex::new(registry)),
                Err(_) => OperationRegistryCapability::Unavailable {
                    reason_code: "state_unavailable",
                },
            },
            None => OperationRegistryCapability::Unavailable {
                reason_code: "configuration_missing",
            },
        };
        let capability_poll_interval = config.capability_poll_interval;
        let operation_tick = config.operation_tick;
        let governed_execution_wait = config.governed_execution_wait;
        let meta_shape_diagnostics = config.meta_shape_diagnostics;
        let save_folders_path = config.save_folders_path.clone();
        let backends = BackendClients::new(config)?;
        let snapshot = backends.probe();
        let probed_at = Instant::now();
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64
            ^ u64::from(std::process::id());
        let probe_timings = ProbeTimings {
            hubu: BackendProbeTiming::new(
                probed_at,
                capability_poll_interval,
                report_unavailable(&snapshot.hubu),
                seed ^ 0x4855_4255,
            ),
            gongbu: BackendProbeTiming::new(
                probed_at,
                capability_poll_interval,
                report_unavailable(&snapshot.gongbu),
                seed ^ 0x474f_4e47_4255,
            ),
        };
        let transition_state = TransitionState::new(&snapshot);
        Ok(Self {
            backends,
            snapshot: Arc::new(Mutex::new(snapshot)),
            transition_state: Arc::new(transition_state),
            capability_poll_interval,
            operation_tick,
            governed_execution_wait,
            probe_timings: Arc::new(Mutex::new(probe_timings)),
            probe_schedule_waker: Arc::new(Mutex::new(None)),
            operation_worker_waker: Arc::new(Mutex::new(None)),
            operation_registry: Arc::new(operation_registry),
            meta_shape_diagnostics,
            save_folders_path,
            approval_portal_addr,
            #[cfg(test)]
            use_capability_snapshot_for_test: false,
        })
    }

    pub fn run(self, input: impl BufRead + Send, output: impl Write) -> io::Result<()> {
        stdio::run(self, input, output)
    }

    pub(crate) fn handle_line(&self, line: &str) -> Option<Value> {
        let request: Request = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(_) => return Some(error_response(Value::Null, -32700, "Parse error")),
        };
        let id = request.id?;
        if request.jsonrpc.as_deref() != Some("2.0") || request.method.is_empty() {
            return Some(error_response(id, -32600, "Invalid Request"));
        }
        let response = match request.method.as_str() {
            "initialize" => {
                if let Some(client) = &self.backends.hubu {
                    client.initialize_session(&request.params);
                }
                success_response(id, self.initialize_result())
            }
            "ping" => success_response(id, json!({})),
            "tools/list" => success_response(id, json!({ "tools": self.list_tools() })),
            "tools/call" => self.call_tool(id, request.params),
            _ => error_response(id, -32601, "Method not found"),
        };
        Some(response)
    }

    fn initialize_result(&self) -> Value {
        let mut capability = self.capabilities();
        capability
            .as_object_mut()
            .expect("capability snapshot is an object")
            .remove("generated_at");
        json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "serverInfo": {
                "name": "hubu-unified-mcp",
                "version": product_version()
            },
            "capabilities": {
                "tools": { "listChanged": true },
                "experimental": {
                    "hubu.dev/unified-mcp": capability
                }
            }
        })
    }

    fn call_tool(&self, id: Value, params: Value) -> Value {
        if self.meta_shape_diagnostics {
            meta_shape::emit(&id, &params);
        }
        let call: ToolCall = match serde_json::from_value::<ToolCall>(params) {
            Ok(call) => call,
            Err(_) => return error_response(id, -32602, "Invalid params"),
        };
        if !call.arguments.is_object() {
            return error_response(id, -32602, "Invalid params");
        }
        if let Some(response) = feedback_call(&id, &call) {
            return response;
        }
        if call.name == "hubu_unified_capabilities" {
            self.refresh_capabilities();
            if call
                .arguments
                .as_object()
                .is_some_and(|arguments| arguments.is_empty())
            {
                let capability = self.capabilities();
                return success_response(
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&capability)
                                .expect("capability snapshot serializes")
                        }],
                        "structuredContent": capability
                    }),
                );
            }
            return error_response(id, -32602, "Invalid params");
        }
        if call.name == "hubu_operation_status" {
            return self.call_operation_status(id, &call.arguments);
        }
        if call.name == resume_operation::TOOL_NAME {
            return resume_operation::call_tool(self, id, call);
        }
        if call.name == artifact_save::TOOL_NAME {
            if !self.operation_registry_available() {
                return error_response(
                    id,
                    -32000,
                    "artifact save requires an available durable operation registry",
                );
            }
            self.refresh_capabilities_if_stale();
            return artifact_save::call_tool(self, id, call);
        }
        if call.name == governed_execution::TOOL_NAME {
            let started = Instant::now();
            let deadline = started + self.governed_execution_wait;
            self.refresh_governed_execution_capabilities();
            return governed_execution::call_tool(self, id, call, started, deadline);
        }
        if REMOVED_OWNER_TOOLS.contains(&call.name.as_str()) {
            return success_response(id, hubu::owner_action_result(&call.name));
        }
        let Some(owner) = DOMAIN_TOOLS
            .iter()
            .find_map(|(name, owner)| (*name == call.name).then_some(*owner))
        else {
            return error_response(id, -32602, "Invalid params");
        };
        if owner == BackendOwner::Gongbu {
            if call.name == "gongbu_create_execution" {
                // Governed execution admission must synchronously validate both
                // backend boundaries immediately before forwarding.
                self.refresh_capabilities();
            } else {
                self.refresh_gongbu_capability_if_stale();
            }
            let snapshot = self.snapshot();
            if let Err(rejection) = tool_availability(&call.name, owner, &snapshot) {
                return backend_error_response(id, &call.name, owner, rejection);
            }
            let client = self
                .backends
                .gongbu
                .as_ref()
                .expect("available Gongbu route has a configured client");
            return self.call_gongbu_tool(id, client, call);
        }
        self.refresh_hubu_capability_if_stale();
        self.call_hubu_tool_and_sync_approval(id, call)
    }

    #[cfg(test)]
    fn call_tool_from_snapshot(&self, id: Value, params: Value) -> Value {
        let call: ToolCall = match serde_json::from_value::<ToolCall>(params) {
            Ok(call) if call.arguments.is_object() => call,
            _ => return error_response(id, -32602, "Invalid params"),
        };
        if let Some(response) = feedback_call(&id, &call) {
            return response;
        }
        if call.name == "hubu_unified_capabilities" {
            if call
                .arguments
                .as_object()
                .is_some_and(|value| value.is_empty())
            {
                let capability = self.capabilities();
                return success_response(
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&capability)
                                .expect("capability snapshot serializes")
                        }],
                        "structuredContent": capability
                    }),
                );
            }
            return error_response(id, -32602, "Invalid params");
        }
        if call.name == "hubu_operation_status" {
            return self.call_operation_status(id, &call.arguments);
        }
        if call.name == resume_operation::TOOL_NAME {
            return resume_operation::call_tool(self, id, call);
        }
        if call.name == artifact_save::TOOL_NAME {
            if !self.operation_registry_available() {
                return error_response(
                    id,
                    -32000,
                    "artifact save requires an available durable operation registry",
                );
            }
            return artifact_save::call_tool(self, id, call);
        }
        if call.name == governed_execution::TOOL_NAME {
            let started = Instant::now();
            let deadline = started + self.governed_execution_wait;
            return governed_execution::call_tool(self, id, call, started, deadline);
        }
        if REMOVED_OWNER_TOOLS.contains(&call.name.as_str()) {
            return success_response(id, hubu::owner_action_result(&call.name));
        }
        let Some(owner) = DOMAIN_TOOLS
            .iter()
            .find_map(|(name, owner)| (*name == call.name).then_some(*owner))
        else {
            return error_response(id, -32602, "Invalid params");
        };
        let snapshot = self.snapshot();
        if let Err(rejection) = tool_availability(&call.name, owner, &snapshot) {
            return backend_error_response(id, &call.name, owner, rejection);
        }
        if owner == BackendOwner::Gongbu {
            let client = self
                .backends
                .gongbu
                .as_ref()
                .expect("available Gongbu route has a configured client");
            return self.call_gongbu_tool(id, client, call);
        }
        self.call_hubu_tool_and_sync_approval(id, call)
    }

    fn call_hubu_tool_and_sync_approval(&self, id: Value, call: ToolCall) -> Value {
        let approval_request_id = matches!(
            call.name.as_str(),
            "hubu_get_spend_approval" | "hubu_prompt_spend_approval"
        )
        .then(|| {
            call.arguments
                .get("approval_request_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .flatten();
        let mut response = hubu::call_tool(self, id.clone(), call);
        let Some(approval_request_id) = approval_request_id else {
            return response;
        };
        if response.get("error").is_some() {
            return response;
        }
        let Some(structured) = response.pointer("/result/structuredContent") else {
            return error_response(id, -32000, "Hubu returned an invalid approval result");
        };
        if response.pointer("/result/isError") == Some(&Value::Bool(true)) {
            // A refusal can close the request as denied. The prompt endpoint
            // reports this status for the approval ID supplied in the request.
            if structured["approval_status"] == "denied"
                && self.operation_registry_available()
                && self
                    .synchronize_approval_status(&approval_request_id, "denied")
                    .is_err()
            {
                return error_response(
                    id,
                    -32000,
                    "approval status could not be synchronized safely",
                );
            }
            if structured["approval_status"] == "pending" {
                self.add_approval_review_link(&mut response["result"], &approval_request_id);
            }
            return response;
        }
        let approval = structured.get("approval").unwrap_or(structured);
        let Some(response_approval_request_id) =
            approval.get("approval_request_id").and_then(Value::as_str)
        else {
            return error_response(id, -32000, "Hubu returned an invalid approval result");
        };
        if !same_approval_request_id(&approval_request_id, response_approval_request_id) {
            return error_response(id, -32000, "Hubu returned a conflicting approval identity");
        }
        let Some(status) = approval
            .get("status")
            .and_then(Value::as_str)
            .filter(|status| matches!(*status, "pending" | "approved" | "denied"))
        else {
            return error_response(id, -32000, "Hubu returned an invalid approval result");
        };
        if self.operation_registry_available()
            && self
                .synchronize_approval_status(response_approval_request_id, status)
                .is_err()
        {
            return error_response(
                id,
                -32000,
                "approval status could not be synchronized safely",
            );
        }
        if status == "pending" {
            self.add_approval_review_link(&mut response["result"], &approval_request_id);
        }
        response
    }

    fn add_approval_review_link(&self, result: &mut Value, approval_request_id: &str) {
        if !is_safe_approval_request_id(approval_request_id) {
            return;
        }
        // The shared approval identifier alphabet leaves only colon to encode.
        let encoded_id = approval_request_id.replace(':', "%3A");
        let structured = &mut result["structuredContent"];
        structured["review_url"] = json!(format!(
            "http://{}/#approvals?request={encoded_id}",
            self.approval_portal_addr,
        ));
        result["content"][0]["text"] =
            json!(serde_json::to_string_pretty(structured).expect("approval result serializes"));
    }

    fn add_pending_operation_review_link(
        &self,
        status: &operation_registry::DurableOperationStatus,
        result: &mut Value,
    ) {
        if status.state == "approval_required" {
            if let Ok(Some(target)) = self.approval_sync_target_for_handle(&status.operation_handle)
            {
                self.add_approval_review_link(result, &target.approval_request_id);
            }
        }
    }

    fn list_tools(&self) -> Vec<Value> {
        self.refresh_capabilities_if_stale();
        self.list_tools_for_snapshot()
    }

    fn refresh_governed_execution_capabilities(&self) {
        #[cfg(test)]
        if self.use_capability_snapshot_for_test {
            return;
        }
        self.refresh_capabilities();
    }

    fn list_tools_for_snapshot(&self) -> Vec<Value> {
        let snapshot = self.snapshot();
        let bound_account = self
            .backends
            .hubu
            .as_ref()
            .is_some_and(|c| c.agent_connection.is_some());
        let mut tools = vec![capability_tool()];
        tools.extend(hubu_feedback::tool_definitions());
        if self.operation_registry_available() {
            tools.push(gongbu::operation_status_definition());
            if tool_availability("hubu_authorize_spend", BackendOwner::Hubu, &snapshot).is_ok() {
                tools.push(resume_operation::tool_definition());
            }
            if governed_execution::backend_availability(&snapshot).is_ok() {
                tools.push(governed_execution::tool_definition(bound_account));
            }
            if let Ok(folders) = self.save_folders() {
                if !folders.is_empty() && artifact_save::backend_availability(&snapshot).is_ok() {
                    tools.push(artifact_save::tool_definition(&folders));
                }
            }
        }
        if tool_availability("hubu_show_policy", BackendOwner::Hubu, &snapshot).is_ok() {
            tools.extend(
                hubu::tool_definitions(bound_account)
                    .into_iter()
                    .filter(|tool| {
                        self.operation_registry_available()
                            || !matches!(
                                tool["name"].as_str(),
                                Some("hubu_authorize_spend" | "hubu_submit_spend")
                            )
                    }),
            );
        }
        tools.extend(gongbu::tool_definitions().into_iter().filter(|tool| {
            let name = tool["name"]
                .as_str()
                .expect("Gongbu tool definition has a name");
            tool_availability(name, BackendOwner::Gongbu, &snapshot).is_ok()
                && (name != "gongbu_create_execution" || self.operation_registry_available())
        }));
        tools
    }

    fn capabilities(&self) -> Value {
        let mut capability = capabilities_value(&self.snapshot());
        let (available, reason_code) = match self.operation_registry.as_ref() {
            OperationRegistryCapability::Available(_) => (true, None),
            OperationRegistryCapability::Unavailable { reason_code } => (false, Some(*reason_code)),
        };
        capability["operation_registry"] = json!({
            "state": if available { "available" } else { "unavailable" },
            "reason_code": reason_code,
            "billable_operations_available": available
        });
        capability["tools"]
            .as_array_mut()
            .expect("capability tools are an array")
            .push(json!({
                "name": "hubu_operation_status",
                "owner": "router",
                "available": available,
                "reason_code": if available { None } else { Some("operation_registry_unavailable") }
            }));
        let (save_available, save_reason) =
            artifact_save::availability(available, &self.snapshot(), &self.save_folders());
        capability["tools"]
            .as_array_mut()
            .expect("capability tools are an array")
            .push(json!({
                "name": artifact_save::TOOL_NAME,
                "owner": "router",
                "available": save_available,
                "reason_code": save_reason
            }));
        capability["tools"]
            .as_array_mut()
            .expect("capability tools are an array")
            .sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
        if !available {
            for tool in capability["tools"]
                .as_array_mut()
                .expect("capability tools are an array")
            {
                if matches!(
                    tool["name"].as_str(),
                    Some(
                        "hubu_authorize_spend"
                            | "hubu_submit_spend"
                            | "gongbu_create_execution"
                            | governed_execution::TOOL_NAME
                            | resume_operation::TOOL_NAME
                    )
                ) {
                    tool["available"] = json!(false);
                    tool["reason_code"] = json!("operation_registry_unavailable");
                }
            }
        }
        capability
    }

    fn save_folders(&self) -> anyhow::Result<Vec<artifact_save::SaveFolder>> {
        artifact_save::folders_for(self.save_folders_path.as_deref())
    }

    fn saved_artifact_context(&self, operation_handle: &str) -> anyhow::Result<(String, String)> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("artifact save requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .saved_artifact_context(operation_handle)
    }

    fn operation_registry_available(&self) -> bool {
        matches!(
            self.operation_registry.as_ref(),
            OperationRegistryCapability::Available(_)
        )
    }

    fn resolve_harness_operation(
        &self,
        identity: &operation_registry::NormalizedHarnessIdentity,
        tool_name: &str,
        arguments: &Value,
    ) -> anyhow::Result<operation_registry::OperationResolution> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!(
                "Hubu billable tools require an available operation registry; configure {OPERATION_STATE_PATH_ENV} to an absolute writable SQLite file"
            );
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resolve_or_allocate(identity, tool_name, arguments)
    }

    fn mark_harness_operation_dispatch_started(
        &self,
        operation_handle: &str,
    ) -> anyhow::Result<Option<Value>> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("Hubu billable tools require an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_dispatch_started(operation_handle)
    }

    fn record_harness_operation_result(
        &self,
        operation_handle: &str,
        result: &Value,
    ) -> anyhow::Result<Value> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("Hubu billable tools require an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_authorization_result(operation_handle, result)
    }

    fn resolve_gongbu_continuation(
        &self,
        auth_token_id: &str,
        arguments: &Value,
    ) -> anyhow::Result<operation_registry::GongbuContinuation> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("Gongbu execution requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resolve_gongbu_continuation(auth_token_id, arguments)
    }

    fn gongbu_continuation_for_execution(
        &self,
        execution_id: &str,
    ) -> anyhow::Result<Option<operation_registry::GongbuContinuation>> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            return Ok(None);
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .continuation_for_execution(execution_id)
    }

    fn record_gongbu_lifecycle(
        &self,
        operation_handle: &str,
        lifecycle: &operation_registry::GongbuLifecycle,
    ) -> anyhow::Result<()> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("Gongbu execution requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_gongbu_lifecycle(operation_handle, lifecycle)
    }

    fn durable_operation_status(
        &self,
        operation_handle: &str,
    ) -> anyhow::Result<operation_registry::DurableOperationStatus> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("durable operation status requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .durable_operation_status(operation_handle)
    }

    fn governed_result(&self, operation_handle: &str) -> anyhow::Result<Option<Value>> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("governed execution result requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .governed_result(operation_handle)
    }

    fn record_governed_result(
        &self,
        operation_handle: &str,
        result: &Value,
    ) -> anyhow::Result<Value> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("governed execution result requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_governed_result(operation_handle, result)
    }

    fn approval_sync_target_for_handle(
        &self,
        operation_handle: &str,
    ) -> anyhow::Result<Option<operation_registry::ApprovalSyncTarget>> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("approval synchronization requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .approval_sync_target_for_handle(operation_handle)
    }

    fn synchronize_approval_status(
        &self,
        approval_request_id: &str,
        status: &str,
    ) -> anyhow::Result<Option<operation_registry::DurableOperationStatus>> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("approval synchronization requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .synchronize_approval_status(approval_request_id, status)
    }

    fn prepare_resume(
        &self,
        operation_handle: &str,
    ) -> anyhow::Result<operation_registry::ResumePreparation> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("operation resume requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prepare_resume(operation_handle)
    }

    fn complete_resume(
        &self,
        plan: &operation_registry::ResumeOperationPlan,
        hubu_result: &Value,
    ) -> anyhow::Result<operation_registry::ResumeCompletion> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("operation resume requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .complete_resume(plan, hubu_result)
    }

    fn synchronize_pending_approval_for_handle(&self, operation_handle: &str) {
        if !self
            .durable_operation_status(operation_handle)
            .is_ok_and(|status| status.state == "approval_required")
        {
            return;
        }
        let Ok(Some(target)) = self.approval_sync_target_for_handle(operation_handle) else {
            return;
        };
        self.refresh_hubu_capability_if_stale();
        let _ = self.call_hubu_tool_and_sync_approval(
            Value::Null,
            ToolCall {
                name: "hubu_get_spend_approval".into(),
                arguments: json!({
                    "approval_request_id": target.approval_request_id
                }),
                meta: None,
            },
        );
    }

    fn fail_pre_execution_operation(
        &self,
        operation_handle: &str,
        result_code: &str,
    ) -> anyhow::Result<operation_registry::DurableOperationStatus> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            anyhow::bail!("pre-execution failure requires an available operation registry");
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fail_pre_execution_operation(operation_handle, result_code)
    }

    /// Read Hubu's authoritative authorization record for a standalone authorization.
    ///
    /// Any executor, not only Gongbu, may resolve, claim and finalize the
    /// continuation through Hubu's executor API without the router observing
    /// it. Hubu remains the only writer of that financial state; the router
    /// only projects it and never infers progress on its own.
    fn observe_standalone_authorization(
        &self,
        operation_handle: &str,
    ) -> Option<StandaloneAuthorizationObservation> {
        let OperationRegistryCapability::Available(registry) = self.operation_registry.as_ref()
        else {
            return None;
        };
        let authorization_id = registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .standalone_authorization_id(operation_handle)
            .ok()
            .flatten()?;
        self.refresh_hubu_capability_if_stale();
        let response = hubu::call_tool(
            self,
            Value::Null,
            ToolCall {
                name: "hubu_get_authorization_record".into(),
                arguments: json!({"authorization_id": authorization_id}),
                meta: None,
            },
        );
        let authorization_record = response
            .get("result")
            .filter(|result| result.get("isError") != Some(&Value::Bool(true)))
            .and_then(|result| result.pointer("/structuredContent/authorization_record"))
            .filter(|authorization_record| {
                authorization_record
                    .get("authorization_id")
                    .and_then(Value::as_str)
                    .is_some_and(|returned| same_approval_request_id(&authorization_id, returned))
            });
        Some(match authorization_record {
            Some(authorization_record) => {
                StandaloneAuthorizationObservation::Verified(authorization_record.clone())
            }
            None => StandaloneAuthorizationObservation::Unverified,
        })
    }

    fn call_operation_status(&self, id: Value, arguments: &Value) -> Value {
        let Some(arguments) = arguments.as_object() else {
            return error_response(id, -32602, "Invalid params");
        };
        if arguments.len() != 1 {
            return error_response(id, -32602, "Invalid params");
        }
        let Some(operation_handle) = arguments.get("operation_handle").and_then(Value::as_str)
        else {
            return error_response(id, -32602, "Invalid params");
        };
        self.synchronize_pending_approval_for_handle(operation_handle);
        match self.durable_operation_status(operation_handle) {
            Ok(status) => {
                let mut result = match self.observe_standalone_authorization(operation_handle) {
                    Some(observation) => {
                        standalone_authorization_status_result(&status, &observation)
                    }
                    None => operation_status_result(&status),
                };
                self.add_pending_operation_review_link(&status, &mut result);
                success_response(id, result)
            }
            Err(_) => error_response(
                id,
                -32000,
                "public operation handle is unknown or unavailable",
            ),
        }
    }

    fn call_gongbu_tool(&self, id: Value, client: &BackendClient, call: ToolCall) -> Value {
        let expected = if call.name == "gongbu_create_execution" {
            let auth_token_id = match gongbu::create_continuation_id(&call.arguments) {
                Ok(auth_token_id) => auth_token_id,
                Err(result) => return success_response(id, result),
            };
            match self.resolve_gongbu_continuation(&auth_token_id, &call.arguments) {
                Ok(continuation) => {
                    let status = match self.durable_operation_status(&continuation.operation_handle)
                    {
                        Ok(status) => status,
                        Err(error) => return error_response(id, -32000, &error.to_string()),
                    };
                    return success_response(id, operation_status_result(&status));
                }
                Err(error) => return error_response(id, -32000, &error.to_string()),
            }
        } else if call.name == "gongbu_get_execution" {
            let execution_id = match gongbu::status_execution_id(&call.arguments) {
                Ok(execution_id) => execution_id,
                Err(result) => return success_response(id, result),
            };
            match self.gongbu_continuation_for_execution(&execution_id) {
                Ok(continuation) => continuation,
                Err(error) => return error_response(id, -32000, &error.to_string()),
            }
        } else {
            None
        };
        let outcome = gongbu::call_tool(client, &call.name, call.arguments, expected.as_ref());
        if let (Some(expected), Some(lifecycle)) = (expected.as_ref(), outcome.lifecycle.as_ref()) {
            if let Err(error) = self.record_gongbu_lifecycle(&expected.operation_handle, lifecycle)
            {
                return error_response(id, -32000, &error.to_string());
            }
        }
        success_response(id, outcome.result)
    }

    fn snapshot(&self) -> CapabilitySnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn refresh_capabilities(&self) {
        let probe_id = self.transition_state.next_probe_id();
        let refreshed = self.backends.probe();
        let hubu_failed = report_unavailable(&refreshed.hubu);
        let gongbu_failed = report_unavailable(&refreshed.gongbu);
        self.transition_state
            .apply_full(&self.snapshot, probe_id, refreshed);
        let now = Instant::now();
        let mut timings = self
            .probe_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        timings
            .hubu
            .record_result(now, self.capability_poll_interval, hubu_failed);
        timings
            .gongbu
            .record_result(now, self.capability_poll_interval, gongbu_failed);
        drop(timings);
        self.wake_probe_monitor();
    }

    fn refresh_hubu_capability(&self) {
        let probe_id = self.transition_state.next_probe_id();
        let refreshed = self.backends.probe_hubu();
        let failed = report_unavailable(&refreshed);
        self.transition_state
            .apply_hubu(&self.snapshot, probe_id, refreshed);
        self.probe_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hubu
            .record_result(Instant::now(), self.capability_poll_interval, failed);
        self.wake_probe_monitor();
    }

    fn refresh_gongbu_capability(&self) {
        let probe_id = self.transition_state.next_probe_id();
        let refreshed = self.backends.probe_gongbu();
        let failed = report_unavailable(&refreshed);
        self.transition_state
            .apply_gongbu(&self.snapshot, probe_id, refreshed);
        self.probe_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .gongbu
            .record_result(Instant::now(), self.capability_poll_interval, failed);
        self.wake_probe_monitor();
    }

    fn refresh_capabilities_if_stale(&self) {
        let now = Instant::now();
        let mut timings = self
            .probe_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hubu_due = timings
            .hubu
            .claim_if_due(now, self.capability_poll_interval);
        let gongbu_due = timings
            .gongbu
            .claim_if_due(now, self.capability_poll_interval);
        drop(timings);
        match (hubu_due, gongbu_due) {
            (true, true) => self.refresh_capabilities(),
            (true, false) => self.refresh_hubu_capability(),
            (false, true) => self.refresh_gongbu_capability(),
            (false, false) => {}
        }
    }

    fn refresh_hubu_capability_if_stale(&self) {
        let due = self
            .probe_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hubu
            .claim_if_due(Instant::now(), self.capability_poll_interval);
        if due {
            self.refresh_hubu_capability();
        }
    }

    fn refresh_gongbu_capability_if_stale(&self) {
        let due = self
            .probe_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .gongbu
            .claim_if_due(Instant::now(), self.capability_poll_interval);
        if due {
            self.refresh_gongbu_capability();
        }
    }

    pub(crate) fn next_capability_probe_delay(&self) -> Duration {
        let now = Instant::now();
        let timings = *self
            .probe_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        timings
            .hubu
            .delay_from(now)
            .min(timings.gongbu.delay_from(now))
    }

    pub(crate) fn refresh_due_capabilities(&self) {
        self.refresh_capabilities_if_stale();
    }

    pub(crate) fn install_probe_schedule_waker(&self, waker: mpsc::Sender<()>) {
        *self
            .probe_schedule_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
    }

    pub(crate) fn install_operation_worker_waker(&self, waker: mpsc::Sender<()>) {
        *self
            .operation_worker_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
    }

    fn wake_operation_worker(&self) {
        let waker = self
            .operation_worker_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(waker) = waker {
            let _ = waker.send(());
        }
    }

    fn wake_probe_monitor(&self) {
        let waker = self
            .probe_schedule_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(waker) = waker {
            let _ = waker.send(());
        }
    }

    fn mark_hubu_unavailable(&self) {
        let probe_id = self.transition_state.next_probe_id();
        self.transition_state
            .mark_hubu_unavailable(&self.snapshot, probe_id);
        self.probe_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hubu
            .record_result(Instant::now(), self.capability_poll_interval, true);
        self.wake_probe_monitor();
    }

    pub(crate) fn take_pending_catalog_transitions(&self) -> usize {
        self.transition_state.take_pending()
    }

    pub(crate) fn reset_catalog_tracking(&self) {
        let snapshot = self.snapshot();
        self.transition_state.reset(&snapshot);
    }
}

fn operation_status_result(status: &operation_registry::DurableOperationStatus) -> Value {
    let denied = matches!(
        status.result_code.as_deref(),
        Some("approval_denied" | "authorization_denied" | "spend_denied")
    );
    let authorization_expired =
        status.result_code.as_deref() == Some("authorization_expired_before_resume");
    let guidance = if let Some(message) = gongbu::refusal_guidance(status.result_code.as_deref()) {
        message
    } else if authorization_expired {
        "The approved authorization expired before it could be resumed. This operation is terminal; create a new logical operation for the work."
    } else if denied {
        hubu::DENIED_OPERATION_GUIDANCE
    } else {
        match status.state.as_str() {
            "authorized" => {
                "Submit this authorization continuation once with gongbu_create_execution."
            }
            "approval_required" => {
                "Human approval is required. Share review_url as Review request when present so the owner can inspect the approval in the portal. After the owner says to approve in the conversation, call hubu_prompt_spend_approval. Keep using the existing operation."
            }
            "resume_required" => {
                "Human approval is recorded. Resume this exact operation once with hubu_resume_operation and its existing operation_handle; do not submit a replacement."
            }
            "awaiting_hubu_result" => {
                "The Hubu result is not established. Do not submit a replacement; redeliver the exact original harness call with the same identity."
            }
            _ if status.terminal() => {
                "This operation is terminal. Do not submit a replacement for this operation."
            }
            _ => {
                "The operation was acknowledged. Do not submit a replacement; observe this operation_handle until it is terminal."
            }
        }
    };
    let mut projection = json!({
        "schema_version": 1,
        "operation_handle": status.operation_handle,
        "state": status.state,
        "terminal": status.terminal(),
        "replacement_safe": status.state == "authorized" || authorization_expired,
        "execution_id": status.execution_id,
        "result": operation_result_projection(status.result_code.as_deref()),
        "updated_at": status.updated_at,
        "guidance": guidance,
    });
    if authorization_expired {
        projection["retry_guidance"] = json!({
            "action": "create_new_operation",
            "message": "The prior approved authorization expired before resume. Create a new logical operation; the expired operation cannot be resumed."
        });
    } else if denied {
        projection["retry_guidance"] = hubu::denied_retry_guidance();
    }
    json!({
        "content": [{"type":"text", "text": serde_json::to_string(&projection).expect("operation status serializes")}],
        "structuredContent": projection,
        "isError": false
    })
}

/// What Hubu reported for a standalone authorization's authorization record.
enum StandaloneAuthorizationObservation {
    /// Hubu's authorization record projection, identity-checked against the stored id.
    Verified(Value),
    /// Hubu could not be read, or returned an unusable or mismatched result.
    Unverified,
}

const STANDALONE_UNVERIFIED_GUIDANCE: &str = "Hubu could not confirm whether an executor has claimed this authorization. Do not submit a replacement; check hubu_operation_status again later.";

/// Status for a standalone authorization, derived from Hubu's authorization record.
///
/// An executor may hold Hubu's claim even after the authorization itself
/// expires, so the router's own token-expiry projection must not decide
/// terminality or replacement safety here. When Hubu cannot be read, the
/// result fails closed: it is marked unverified and never replacement-safe.
fn standalone_authorization_status_result(
    status: &operation_registry::DurableOperationStatus,
    observation: &StandaloneAuthorizationObservation,
) -> Value {
    let verified = match observation {
        StandaloneAuthorizationObservation::Verified(authorization_record) => {
            Some(authorization_record)
        }
        StandaloneAuthorizationObservation::Unverified => None,
    };
    let authorization_record_status = verified
        .and_then(|authorization_record| authorization_record.get("status"))
        .and_then(Value::as_str);
    let (state, terminal, replacement_safe, result_code, guidance) = match authorization_record_status {
        Some("authorized") => (
            "authorized",
            false,
            true,
            None,
            "Hubu authorized this operation and no executor has claimed it. Hand this authorization continuation to exactly one executor: gongbu_create_execution for Gongbu, or your own executor through the Hubu executor API.",
        ),
        Some("claimed") => (
            "executing",
            false,
            false,
            None,
            "An executor holds Hubu's claim for this authorization. Do not submit a replacement; observe this operation_handle until it is settled or released.",
        ),
        Some("settled") => (
            "settled",
            true,
            false,
            Some("executor_settled"),
            "The executor settled this operation with Hubu. This operation is terminal. Do not submit a replacement.",
        ),
        Some("released") => (
            "released",
            true,
            false,
            Some("executor_released"),
            "The executor released this authorization without billable work. This operation is terminal; new work needs a new logical operation.",
        ),
        Some("expired") => (
            "expired",
            true,
            true,
            Some("authorization_expired_unclaimed"),
            "The authorization expired before any executor claimed it. This operation is terminal; create a new logical operation for the work.",
        ),
        Some("reconciliation_required") => (
            "reconciliation_required",
            false,
            false,
            Some("reconciliation_required"),
            "The executor's claim expired before settlement. A human must reconcile it with provider billing evidence. Do not submit a replacement.",
        ),
        // Fail closed: without Hubu's answer the router cannot tell whether
        // an executor holds a claim, so the operation is neither terminal nor
        // replaceable.
        _ => ("unverified", false, false, None, STANDALONE_UNVERIFIED_GUIDANCE),
    };
    let hubu_verified = verified.is_some()
        && matches!(
            authorization_record_status,
            Some(
                "authorized"
                    | "claimed"
                    | "settled"
                    | "released"
                    | "expired"
                    | "reconciliation_required"
            )
        );
    let mut projection = json!({
        "schema_version": 1,
        "operation_handle": status.operation_handle,
        "state": state,
        "terminal": terminal,
        "replacement_safe": replacement_safe,
        "execution_id": status.execution_id,
        "result": operation_result_projection(result_code),
        "updated_at": status.updated_at,
        "guidance": guidance,
        "authority": {
            "source": "hubu_authorization_record",
            "verified": hubu_verified,
        },
    });
    if let (true, Some(authorization_record)) =
        (authorization_record_status == Some("settled"), verified)
    {
        if let Some(receipt) = authorization_record
            .get("receipt")
            .filter(|receipt| receipt.is_object())
        {
            projection["settlement"] = json!({
                "actual_vendor_cost": receipt.get("actual_vendor_cost"),
                "budget_charge": receipt.get("budget_charge"),
                "currency": receipt.get("currency"),
            });
        }
    }
    if let Some(outcome) = verified
        .and_then(|authorization_record| {
            authorization_record.pointer("/claim/reconciliation_outcome")
        })
        .filter(|outcome| outcome.is_string())
    {
        projection["reconciliation_outcome"] = outcome.clone();
    }
    if authorization_record_status == Some("expired") {
        projection["retry_guidance"] = json!({
            "action": "create_new_operation",
            "message": "The authorization expired unclaimed. Create a new logical operation for the work."
        });
    }
    json!({
        "content": [{"type":"text", "text": serde_json::to_string(&projection).expect("operation status serializes")}],
        "structuredContent": projection,
        "isError": false
    })
}

fn operation_result_projection(code: Option<&str>) -> Option<Value> {
    code.map(|code| {
        if let Some(diagnostic) = gongbu::AdmissionDiagnostic::from_durable_result_code(code) {
            json!({
                "code": "execution_request_invalid",
                "reason_code": diagnostic.reason_code(),
                "fields": diagnostic.fields(),
            })
        } else {
            json!({"code": code})
        }
    })
}

fn is_approval_portal_addr(address: &SocketAddr) -> bool {
    address.ip().is_loopback()
        && address.port() != 0
        && !matches!(address, SocketAddr::V6(address) if address.scope_id() != 0)
}

fn is_safe_approval_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | ':')
        })
}

fn same_approval_request_id(requested: &str, returned: &str) -> bool {
    match (
        uuid::Uuid::parse_str(requested),
        uuid::Uuid::parse_str(returned),
    ) {
        (Ok(requested), Ok(returned)) => requested == returned,
        _ => requested == returned,
    }
}

fn report_unavailable(report: &capability::BackendReport) -> bool {
    matches!(report.state, capability::BackendState::Unavailable)
}

fn feedback_call(id: &Value, call: &ToolCall) -> Option<Value> {
    let result = match call.name.as_str() {
        hubu_feedback::GUIDANCE_TOOL
            if call.arguments.as_object().is_some_and(|v| v.is_empty()) =>
        {
            Ok(hubu_feedback::guidance())
        }
        hubu_feedback::GUIDANCE_TOOL => Err("Feedback guidance takes no arguments."),
        hubu_feedback::PREPARE_TOOL => hubu_feedback::prepare(
            call.arguments.clone(),
            product_version(),
            &format!("{}-{}", env::consts::OS, env::consts::ARCH),
        ),
        _ => return None,
    };
    Some(match result {
        Ok(value) => success_response(
            id.clone(),
            json!({"content":[{"type":"text","text":serde_json::to_string_pretty(&value).expect("feedback serializes")}],"structuredContent":value}),
        ),
        Err(message) => success_response(
            id.clone(),
            json!({"isError":true,"content":[{"type":"text","text":message}]}),
        ),
    })
}

fn capability_tool() -> Value {
    json!({
        "name": "hubu_unified_capabilities",
        "description": "Read the unified MCP contract and current backend capability snapshot.",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false
        },
        "annotations": {
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        }
    })
}

#[derive(Deserialize)]
struct Request {
    jsonrpc: Option<String>,
    id: Option<Value>,
    #[serde(default)]
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCall {
    name: String,
    #[serde(default = "empty_object")]
    arguments: Value,
    #[serde(default, rename = "_meta")]
    meta: Option<Value>,
}

fn empty_object() -> Value {
    json!({})
}

fn success_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

pub fn run_stdio_from_env(
    input: impl BufRead + Send,
    output: impl Write,
) -> Result<(), StartupError> {
    let config = Config::from_env()?;
    Server::new(config)?.run(input, output)?;
    Ok(())
}

pub use agent_credential::CREDENTIAL_FILE_FLAG;

/// Starts the server for one agent whose credential lives in
/// `credential_file` (`--credential-file`), registering it on first start.
/// A credential that cannot be loaded or registered leaves the Hubu backend
/// unconfigured for this run and is reported on stderr; Gongbu is unaffected.
pub fn run_stdio_with_credential_file(
    credential_file: &Path,
    input: impl BufRead + Send,
    output: impl Write,
) -> Result<(), StartupError> {
    let endpoint = env::var(HUBU_ENDPOINT_ENV).ok();
    let agent_token =
        match agent_credential::load_or_register(credential_file, endpoint.as_deref(), |name| {
            env::var(name).ok()
        }) {
            Ok(credential) => {
                if let Some(notice) = credential.startup_notice() {
                    eprintln!("hubu-unified-mcp: {notice}");
                }
                Some(credential.into_token())
            }
            Err(error) => {
                eprintln!(
                    "hubu-unified-mcp: {error}. Hubu tools are unavailable until the next start."
                );
                None
            }
        };
    let config = Config::from_env_with_agent_credential(agent_token)?;
    Server::new(config)?.run(input, output)?;
    Ok(())
}

#[derive(Debug, Error)]
pub enum StartupError {
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
    #[error("stdio transport failed: {0}")]
    Io(#[from] io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn lookup<'a>(values: &'a [(&'a str, &'a str)]) -> impl FnMut(&str) -> Option<String> + 'a {
        move |name| {
            values
                .iter()
                .find_map(|(key, value)| (*key == name).then(|| (*value).to_owned()))
        }
    }

    #[test]
    fn validates_independent_backend_configuration() {
        let config = Config::from_lookup(lookup(&[
            (OPERATION_STATE_PATH_ENV, "/tmp/hubu-unified-test.sqlite3"),
            (HUBU_ENDPOINT_ENV, "https://hubu.example.test/api"),
            (HUBU_TOKEN_ENV, "hubu-secret"),
            (GONGBU_ENDPOINT_ENV, "http://127.0.0.1:8788"),
            (GONGBU_TOKEN_ENV, "gongbu-secret"),
        ]))
        .unwrap();

        assert_eq!(config.hubu.as_ref().unwrap().owner(), BackendOwner::Hubu);
        assert_eq!(
            config.hubu.as_ref().unwrap().endpoint().as_str(),
            "https://hubu.example.test/api/"
        );
        assert_eq!(
            config.gongbu.as_ref().unwrap().endpoint().as_str(),
            "http://127.0.0.1:8788/"
        );
    }

    #[test]
    fn validates_approval_portal_listener() {
        assert_eq!(
            Config::from_lookup(lookup(&[]))
                .unwrap()
                .approval_portal_addr,
            "127.0.0.1:8790".parse().unwrap(),
        );
        assert_eq!(
            Config::from_lookup(lookup(&[(APPROVAL_PORTAL_ADDR_ENV, "[::1]:4567")]))
                .unwrap()
                .approval_portal_addr,
            "[::1]:4567".parse().unwrap(),
        );
        for value in [
            "0.0.0.0:8790",
            "127.0.0.1:0",
            "http://127.0.0.1:8790",
            "[::1%1]:8790",
        ] {
            assert_eq!(
                Config::from_lookup(lookup(&[(APPROVAL_PORTAL_ADDR_ENV, value)])).unwrap_err(),
                ConfigError::InvalidApprovalPortalAddr,
            );
        }
    }

    #[test]
    fn meta_shape_diagnostics_are_opt_in() {
        assert!(
            !Config::from_lookup(lookup(&[]))
                .unwrap()
                .meta_shape_diagnostics
        );
        assert!(
            !Config::from_lookup(lookup(&[(META_SHAPE_DIAGNOSTICS_ENV, "0")]))
                .unwrap()
                .meta_shape_diagnostics
        );
        assert!(
            Config::from_lookup(lookup(&[(META_SHAPE_DIAGNOSTICS_ENV, "1")]))
                .unwrap()
                .meta_shape_diagnostics
        );
    }

    #[test]
    fn preallocated_operation_key_database_requires_an_absolute_path() {
        let config = Config::from_lookup(lookup(&[
            (OPERATION_STATE_PATH_ENV, "/tmp/hubu-unified-test.sqlite3"),
            (OPERATION_KEY_DB_ENV, "/tmp/hubu-operation-keys.sqlite3"),
        ]))
        .unwrap();
        assert_eq!(
            config.preallocated_operation_key_path.as_deref(),
            Some(Path::new("/tmp/hubu-operation-keys.sqlite3"))
        );

        assert_eq!(
            Config::from_lookup(lookup(&[(OPERATION_KEY_DB_ENV, "relative.sqlite3")])).unwrap_err(),
            ConfigError::InvalidOperationKeyDbPath
        );
    }

    #[test]
    fn validates_injectable_capability_poll_interval() {
        assert_eq!(poll_interval(None).unwrap(), Duration::from_secs(30));
        assert_eq!(
            poll_interval(Some("10".into())).unwrap(),
            Duration::from_millis(10)
        );
        assert_eq!(
            poll_interval(Some("60000".into())).unwrap(),
            Duration::from_secs(60)
        );
        assert_eq!(
            poll_interval(Some("9".into())).unwrap_err(),
            ConfigError::InvalidPollInterval
        );
        assert_eq!(
            poll_interval(Some("secret/path".into())).unwrap_err(),
            ConfigError::InvalidPollInterval
        );
    }

    #[test]
    fn validates_injectable_durable_operation_tick() {
        assert_eq!(operation_tick(None).unwrap(), Duration::from_secs(1));
        assert_eq!(
            operation_tick(Some("10".into())).unwrap(),
            Duration::from_millis(10)
        );
        assert_eq!(
            operation_tick(Some("1000".into())).unwrap(),
            Duration::from_secs(1)
        );
        assert_eq!(
            operation_tick(Some("9".into())).unwrap_err(),
            ConfigError::InvalidOperationTick
        );
    }

    #[test]
    fn validates_bounded_governed_execution_wait() {
        assert_eq!(
            governed_execution_wait(None).unwrap(),
            Duration::from_secs(45)
        );
        assert_eq!(
            governed_execution_wait(Some("10".into())).unwrap(),
            Duration::from_millis(10)
        );
        assert_eq!(
            governed_execution_wait(Some("45000".into())).unwrap(),
            Duration::from_secs(45)
        );
        assert_eq!(
            governed_execution_wait(Some("45001".into())).unwrap_err(),
            ConfigError::InvalidGovernedExecutionWait
        );
    }

    #[test]
    fn standalone_authorization_status_follows_hubu_authorization_record_and_fails_closed() {
        // The router's own projection has already given up on this expired
        // continuation; Hubu's authorization_record is what decides the answer.
        let stored = operation_registry::DurableOperationStatus {
            operation_handle: format!("hubu:public-operation:v1:{}", "b".repeat(32)),
            state: "failed".into(),
            execution_id: None,
            result_code: Some("authorization_continuation_unavailable".into()),
            updated_at: "2026-10-01T00:00:00.000Z".into(),
        };
        let authorization_record = |status: &str| {
            json!({
                "authorization_id": "authorization_record-1",
                "status": status,
                "claim": {"reconciliation_outcome": null},
                "receipt": {
                    "actual_vendor_cost": {"amount": "3500001", "scale": 6, "currency": "usd"},
                    "budget_charge": {"units": "3500001", "scale": 6, "currency": "usd", "display": "3.500001"},

                    "currency": "usd",
                    "provider_request_reference": {"digest": "sha256:private", "redacted": true},
                    "artifact_reference": {"digest": "sha256:artifact", "redacted": true}
                }
            })
        };
        for (hubu_status, state, terminal, replacement_safe, result) in [
            ("authorized", "authorized", false, true, Value::Null),
            ("claimed", "executing", false, false, Value::Null),
            (
                "settled",
                "settled",
                true,
                false,
                json!({"code": "executor_settled"}),
            ),
            (
                "released",
                "released",
                true,
                false,
                json!({"code": "executor_released"}),
            ),
            (
                "expired",
                "expired",
                true,
                true,
                json!({"code": "authorization_expired_unclaimed"}),
            ),
            (
                "reconciliation_required",
                "reconciliation_required",
                false,
                false,
                json!({"code": "reconciliation_required"}),
            ),
        ] {
            let observation =
                StandaloneAuthorizationObservation::Verified(authorization_record(hubu_status));
            let result_value = standalone_authorization_status_result(&stored, &observation);
            let projected = &result_value["structuredContent"];
            assert_eq!(projected["state"], state, "{hubu_status}");
            assert_eq!(projected["terminal"], terminal, "{hubu_status}");
            assert_eq!(
                projected["replacement_safe"], replacement_safe,
                "{hubu_status}"
            );
            assert_eq!(projected["result"], result, "{hubu_status}");
            assert_eq!(projected["authority"]["verified"], true, "{hubu_status}");
            assert!(
                !projected["guidance"]
                    .as_str()
                    .unwrap()
                    .contains("gongbu_create_execution")
                    || hubu_status == "authorized",
                "guidance must be executor-neutral after a claim"
            );
            let serialized = result_value.to_string();
            for private in [
                "sha256:private",
                "sha256:artifact",
                "auth_token_id",
                "operation_key",
            ] {
                assert!(
                    !serialized.contains(private),
                    "{hubu_status} leaked {private}"
                );
            }
        }
        let settled = standalone_authorization_status_result(
            &stored,
            &StandaloneAuthorizationObservation::Verified(authorization_record("settled")),
        );
        assert_eq!(
            settled["structuredContent"]["settlement"],
            json!({
                "actual_vendor_cost": {"amount": "3500001", "scale": 6, "currency": "usd"},
                "budget_charge": {"units": "3500001", "scale": 6, "currency": "usd", "display": "3.500001"},

                "currency": "usd"
            })
        );

        // Unreachable Hubu, or a status the router cannot interpret, is
        // neither terminal nor replaceable.
        for observation in [
            StandaloneAuthorizationObservation::Unverified,
            StandaloneAuthorizationObservation::Verified(authorization_record("unknown")),
        ] {
            let result_value = standalone_authorization_status_result(&stored, &observation);
            let projected = &result_value["structuredContent"];
            assert_eq!(projected["state"], "unverified");
            assert_eq!(projected["terminal"], false);
            assert_eq!(projected["replacement_safe"], false);
            assert_eq!(projected["authority"]["verified"], false);
        }
    }

    #[test]
    fn public_operation_status_is_terminal_actionable_and_secret_free() {
        let status = operation_registry::DurableOperationStatus {
            operation_handle: format!("hubu:public-operation:v1:{}", "a".repeat(32)),
            state: "failed".into(),
            execution_id: Some("execution-public".into()),
            result_code: Some("reconciliation_exhausted".into()),
            updated_at: "2026-08-25T00:00:00.000Z".into(),
        };
        let response = operation_status_result(&status);
        assert_eq!(response["structuredContent"]["terminal"], true);
        assert_eq!(response["structuredContent"]["replacement_safe"], false);
        assert_eq!(
            response["structuredContent"]["result"]["code"],
            "reconciliation_exhausted"
        );
        assert!(response["structuredContent"]["guidance"]
            .as_str()
            .unwrap()
            .contains("Do not submit a replacement"));
        let serialized = response.to_string();
        for private in [
            "operation_key",
            "auth_token_id",
            "provider-secret",
            "storage_path",
        ] {
            assert!(!serialized.contains(private));
        }
    }

    #[test]
    fn denied_operation_status_requires_a_new_logical_operation() {
        for result_code in ["authorization_denied", "spend_denied"] {
            let response = operation_status_result(&operation_registry::DurableOperationStatus {
                operation_handle: format!("hubu:public-operation:v1:{}", "e".repeat(32)),
                state: "failed".into(),
                execution_id: None,
                result_code: Some(result_code.into()),
                updated_at: "2026-08-28T00:00:00.000Z".into(),
            });
            let structured = &response["structuredContent"];
            assert_eq!(structured["terminal"], true);
            assert_eq!(structured["replacement_safe"], false);
            assert_eq!(
                structured["retry_guidance"]["action"],
                "create_new_operation"
            );
            assert!(structured["guidance"]
                .as_str()
                .unwrap()
                .contains("new logical operation"));
            assert!(!response.to_string().contains("operation_key"));
            assert!(!response.to_string().contains("reuse_operation_key"));
        }
    }

    #[test]
    fn expired_approval_status_is_terminal_and_replacement_safe() {
        let response = operation_status_result(&operation_registry::DurableOperationStatus {
            operation_handle: format!("hubu:public-operation:v1:{}", "f".repeat(32)),
            state: "failed".into(),
            execution_id: None,
            result_code: Some("authorization_expired_before_resume".into()),
            updated_at: "2026-08-28T00:00:00.000Z".into(),
        });
        let structured = &response["structuredContent"];
        assert_eq!(structured["terminal"], true);
        assert_eq!(structured["replacement_safe"], true);
        assert_eq!(
            structured["retry_guidance"]["action"],
            "create_new_operation"
        );
        assert!(structured["guidance"].as_str().unwrap().contains("expired"));
        assert!(structured["guidance"]
            .as_str()
            .unwrap()
            .contains("new logical operation"));
    }

    #[test]
    fn durable_admission_diagnostics_project_static_public_fields() {
        let cases = [
            (
                "execution_request_target_id_not_selectable",
                "target_not_selectable",
                json!(["target_id"]),
            ),
            (
                "execution_request_pricing_selector_not_matched",
                "pricing_selector_not_matched",
                json!(["input.image_size"]),
            ),
            (
                "execution_request_input_artifact_unavailable",
                "input_artifact_unavailable",
                json!(["input.input_images"]),
            ),
        ];
        for (internal_code, reason_code, fields) in cases {
            let response = operation_status_result(&operation_registry::DurableOperationStatus {
                operation_handle: format!("hubu:public-operation:v1:{}", "d".repeat(32)),
                state: "failed".into(),
                execution_id: None,
                result_code: Some(internal_code.into()),
                updated_at: "2026-08-25T00:00:00.000Z".into(),
            });
            let structured = &response["structuredContent"];
            assert_eq!(
                structured["result"],
                json!({
                    "code": "execution_request_invalid",
                    "reason_code": reason_code,
                    "fields": fields,
                })
            );
            assert_eq!(structured["terminal"], true);
            assert_eq!(structured["replacement_safe"], false);
            let text: Value =
                serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(text, *structured);
            assert!(!response.to_string().contains(internal_code));
        }

        assert_eq!(
            operation_result_projection(Some("execution_request_invalid")),
            Some(json!({"code":"execution_request_invalid"}))
        );
    }

    #[test]
    fn pre_execution_status_never_offers_continuation_for_required_approval() {
        let response = operation_status_result(&operation_registry::DurableOperationStatus {
            operation_handle: format!("hubu:public-operation:v1:{}", "b".repeat(32)),
            state: "approval_required".into(),
            execution_id: None,
            result_code: Some("human_approval_required".into()),
            updated_at: "2026-08-25T00:00:00.000Z".into(),
        });
        assert_eq!(response["structuredContent"]["terminal"], false);
        assert_eq!(response["structuredContent"]["replacement_safe"], false);
        let guidance = response["structuredContent"]["guidance"].as_str().unwrap();
        assert!(guidance.contains("Human approval"));
        assert!(!guidance.contains("gongbu_create_execution"));
    }

    #[test]
    fn missing_operation_registry_preserves_non_billable_startup() {
        let server = Server::new(Config::from_lookup(lookup(&[])).unwrap()).unwrap();
        let capability = server.capabilities();
        assert_eq!(capability["operation_registry"]["state"], "unavailable");
        assert_eq!(
            capability["operation_registry"]["reason_code"],
            "configuration_missing"
        );
        assert_eq!(server.list_tools_for_snapshot().len(), 3);
    }

    #[test]
    fn broken_operation_registry_degrades_billable_capability_without_startup_failure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state-directory");
        std::fs::create_dir(&path).unwrap();
        let server = Server::new(Config {
            operation_state_path: Some(path),
            ..Config::default()
        })
        .unwrap();
        let capability = server.capabilities();
        assert_eq!(capability["operation_registry"]["state"], "unavailable");
        assert_eq!(
            capability["operation_registry"]["reason_code"],
            "state_unavailable"
        );
    }

    #[test]
    fn in_memory_operation_registry_is_rejected_for_runtime_configuration() {
        let server = Server::new(Config {
            operation_state_path: Some(PathBuf::from(":memory:")),
            ..Config::default()
        })
        .unwrap();
        let capability = server.capabilities();
        assert_eq!(capability["operation_registry"]["state"], "unavailable");
        assert_eq!(
            capability["operation_registry"]["reason_code"],
            "configuration_invalid"
        );
    }

    #[test]
    fn probe_timing_jitters_backs_off_and_resets_after_recovery() {
        let now = Instant::now();
        let base = Duration::from_secs(30);
        let mut timing = BackendProbeTiming::new(now, base, true, 11);
        let first = timing.next_probe_at.duration_since(now);
        timing.record_result(now, base, true);
        let second = timing.next_probe_at.duration_since(now);
        timing.record_result(now, base, true);
        let third = timing.next_probe_at.duration_since(now);

        assert!((Duration::from_secs(24)..=Duration::from_secs(36)).contains(&first));
        assert!(second > first);
        assert!(third > second);

        timing.record_result(now, base, false);
        let recovered = timing.next_probe_at.duration_since(now);
        assert!((Duration::from_secs(24)..=Duration::from_secs(36)).contains(&recovered));
    }

    #[test]
    fn short_poll_interval_backoff_reaches_the_configured_cap() {
        let now = Instant::now();
        let base = Duration::from_secs(1);
        let mut timing = BackendProbeTiming::new(now, base, true, 19);
        for _ in 0..9 {
            timing.record_result(now, base, true);
        }

        let capped = timing.next_probe_at.duration_since(now);
        assert!((Duration::from_secs(240)..=Duration::from_secs(300)).contains(&capped));
    }

    #[test]
    fn forced_refresh_wakes_the_probe_monitor() {
        let server = Server::new(Config::default()).unwrap();
        let (wake_tx, wake_rx) = mpsc::channel();
        server.install_probe_schedule_waker(wake_tx);

        server.refresh_capabilities();

        wake_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("forced refresh must wake the probe monitor");
    }

    #[test]
    fn backend_probe_backoff_is_independent() {
        let now = Instant::now();
        let base = Duration::from_secs(30);
        let mut hubu = BackendProbeTiming::new(now, base, true, 13);
        let mut gongbu = BackendProbeTiming::new(now, base, false, 17);
        hubu.record_result(now, base, true);
        gongbu.record_result(now, base, false);

        assert!(hubu.next_probe_at.duration_since(now) > gongbu.next_probe_at.duration_since(now));
    }

    #[test]
    fn incomplete_pair_is_unconfigured_without_blocking_the_other_backend() {
        let config = Config::from_lookup(lookup(&[
            (OPERATION_STATE_PATH_ENV, "/tmp/hubu-unified-test.sqlite3"),
            (HUBU_ENDPOINT_ENV, "http://hubu.test"),
            (HUBU_TOKEN_ENV, "hubu-secret"),
            (GONGBU_ENDPOINT_ENV, "http://gongbu.test"),
        ]))
        .unwrap();

        assert!(config.hubu.is_some());
        assert!(config.gongbu.is_none());
        let capability = Server::new(config).unwrap().capabilities();
        assert_eq!(capability["backends"]["hubu"]["state"], "unavailable");
        assert_eq!(capability["backends"]["gongbu"]["state"], "unconfigured");
    }

    #[test]
    fn rejects_credential_bearing_endpoint_configuration() {
        assert_eq!(
            Config::from_lookup(lookup(&[
                (OPERATION_STATE_PATH_ENV, "/tmp/hubu-unified-test.sqlite3"),
                (GONGBU_ENDPOINT_ENV, "https://secret@gongbu.test"),
                (GONGBU_TOKEN_ENV, "never-print-me"),
            ]))
            .unwrap_err(),
            ConfigError::InvalidEndpoint(BackendOwner::Gongbu)
        );
    }

    #[test]
    fn configuration_diagnostics_redact_credentials() {
        let secret = "credential-that-must-not-appear";
        let config = BackendConfig::new(BackendOwner::Hubu, "https://hubu.test", secret).unwrap();
        let debug = format!("{config:?}");
        assert!(!debug.contains(secret));

        let error = BackendConfig::new(BackendOwner::Hubu, "https://url-secret@hubu.test", secret)
            .unwrap_err()
            .to_string();
        assert!(!error.contains("url-secret"));
        assert!(!error.contains(secret));
    }

    #[test]
    fn initialize_and_list_tools_expose_only_the_shell() {
        let server = Server::new(Config::default()).unwrap();
        let input = Cursor::new(
            concat!(
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n",
                "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n"
            )
            .as_bytes(),
        );
        let mut output = Vec::new();
        server.run(input, &mut output).unwrap();
        let responses = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(
            responses[0]["result"]["protocolVersion"],
            MCP_PROTOCOL_VERSION
        );
        assert_eq!(
            responses[0]["result"]["serverInfo"]["name"],
            "hubu-unified-mcp"
        );
        assert_eq!(
            responses[0]["result"]["capabilities"]["tools"]["listChanged"],
            true
        );
        let tools = responses[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert_eq!(tools[0]["name"], "hubu_unified_capabilities");
    }

    #[test]
    fn capability_call_accepts_trusted_metadata() {
        let server = Server::new(Config::default()).unwrap();
        let input = Cursor::new(
            concat!(
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",",
                "\"params\":{\"name\":\"hubu_unified_capabilities\",\"arguments\":{},",
                "\"_meta\":{\"hubu.dev/platform-invocation\":{\"operation_key\":\"opaque\"}}}}\n"
            )
            .as_bytes(),
        );
        let mut output = Vec::new();
        server.run(input, &mut output).unwrap();
        let response: Value = serde_json::from_slice(&output).unwrap();

        assert!(response.get("error").is_none());
        assert_eq!(
            response["result"]["structuredContent"]["contract_version"],
            UNIFIED_CONTRACT_VERSION
        );
    }

    #[test]
    fn capability_placeholder_is_contract_shaped_and_secret_free() {
        let config = Config {
            hubu: Some(
                BackendConfig::new(BackendOwner::Hubu, "https://hubu.test", "hubu-secret").unwrap(),
            ),
            gongbu: Some(
                BackendConfig::new(BackendOwner::Gongbu, "https://gongbu.test", "gongbu-secret")
                    .unwrap(),
            ),
            ..Config::default()
        };
        let server = Server::new(config).unwrap();
        let capability = server.capabilities();
        let serialized = capability.to_string();

        assert_eq!(capability["contract_version"], UNIFIED_CONTRACT_VERSION);
        assert_eq!(capability["routing_revision"], ROUTING_REVISION);
        assert_eq!(capability["tools"].as_array().unwrap().len(), 25);
        assert_eq!(capability["backends"]["hubu"]["state"], "unavailable");
        assert!(!serialized.contains("hubu.test"));
        assert!(!serialized.contains("gongbu.test"));
        assert!(!serialized.contains("secret"));
    }

    #[test]
    fn initialize_extension_matches_capability_schema_without_timestamp() {
        let server = Server::new(Config::default()).unwrap();
        let mut capability = server.capabilities();
        capability.as_object_mut().unwrap().remove("generated_at");
        assert_eq!(
            server.initialize_result()["capabilities"]["experimental"]["hubu.dev/unified-mcp"],
            capability
        );
    }

    #[test]
    fn eof_is_a_graceful_shutdown() {
        let server = Server::new(Config::default()).unwrap();
        let mut output = Vec::new();
        server
            .run(Cursor::new(Vec::<u8>::new()), &mut output)
            .unwrap();
        assert!(output.is_empty());
    }
}
