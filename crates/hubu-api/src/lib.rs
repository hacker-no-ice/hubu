mod agent_credentials;
mod agent_identity;
mod financial_observer;
mod governance;
mod governance_overrides;
mod history;
mod owner_presence;
mod owner_routes;
mod read_scope;
use owner_routes::{owner_presence_records, route};
use read_scope::ReadScope;
use stack_bootstrap::grant::{self, Grant, SignedGrant};
use std::{
    collections::{BTreeMap, HashMap},
    env,
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    sync::{Arc, Mutex},
    time::{Duration as StdDuration, Instant},
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use hubu_common::{
    build::{build_info, EXECUTOR_CONTRACT, SUPPORTED_EXECUTOR_CONTRACTS},
    execution_scope::{
        resolve_execution_scope, ExecutionScope, ExecutionScopeSelector, ScopeIdentity,
        EXECUTION_SCOPE_SCHEMA_VERSION, EXECUTION_SCOPE_TARGET_SCHEMA_VERSION,
    },
    ids::{
        AgentId, AgentSessionId, BudgetId, BudgetVersionId, SpendAuthTokenId, SpendDecisionId,
        SpendExecutorClaimId, SpendingTargetId, UserId,
    },
    models::account::{AccountStatus, AgentAccount},
    models::identity::{
        AgentType, CodeReference, ModelIdentity, RuntimeEnvironment, RuntimeIdentity,
    },
    models::{User, UserContext},
    money::{Amount, Currency, ACCOUNTING_SCALE},
    time::TimePeriod,
};
use hubu_core::{
    app::{
        ApprovedSpendAuthorization, AuthorizeSpendRequest, BudgetHoldUpdate,
        ClaimExecutorSpendRequest, ExecutorClaimReconciliationOutcome, ExecutorClaimService,
        ExecutorClaimState, FailedPaymentHoldPolicy, FinalizeExecutorClaimRequest,
        HumanApprovalDecision, ReconcileExecutorClaimRequest, RejectedSpendAuthorization,
        SettleExecutorClaimRequest, SpendApprovalError, SpendApprovalService,
        SpendAuthorizationOutcome, SpendPaymentSpec,
    },
    budget::{
        BudgetAdministrativeState, BudgetHold, BudgetHoldStatus, BudgetLimitUpdateError,
        BudgetManager, BudgetUpdateError, BudgetVersion, BudgetVersionProvenance,
        BudgetWithBalance, CreateSingleBudgetRequest, EvaluatedBudget, ReserveBudgetResponse,
        UpdateBudgetLimitRequest,
    },
    persistence::{
        BudgetRepository, PolicyAssignmentScope, PolicyRepository, SpendRepository,
        SpendingTargetRepository, SqliteGovernanceRepository,
    },
    policy::{
        condition::{Condition, Field, PolicyValue},
        engine::validate_policy,
        error::PolicyLoadError,
        model::{Effect, Policy, Rule},
    },
    registration::{AgentWithAccount, RegisterAgentRequest, RegistrationManager},
    spend::{
        LeaseConfig, SpendAttemptAuditRecord, SpendAuthorizationDecision, SpendDecisionRecord,
        SpendExecutorClaimRecord, SpendExecutorClaimStatus, SpendExecutorSettlementReceipt,
        SpendExecutorVendorCost, SpendManager, SpendPaymentValidationRequest, SpendRetryGuidance,
    },
    spending_target::{
        periods_overlap, CreateSpendingTargetRequest, SpendingTarget, SpendingTargetManager,
        SpendingTargetStatus,
    },
    telemetry::{configure_file_logging, log_event},
    user::{CreateUserRequest, UserManager},
};
use hubu_wallet::{
    LedgerTransaction, MockPaymentRail, PaymentAttemptRepository, PaymentDestination, PaymentError,
    PaymentManager, PaymentRailKind, PaymentRequest, PaymentStatus, SpendAuthorizationValidator,
    SqliteLedger, SqlitePaymentAttemptRepository,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub mod launch_config;

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8787";
const AUTH_TOKEN_ENV: &str = "HUBU_AUTH_TOKEN";
const AUTH_TOKEN_FILE_ENV: &str = "HUBU_AUTH_TOKEN_FILE";
const DEFAULT_AUTH_TOKEN_FILE: &str = "hubu.auth-token";
const AGENT_TOKEN_ENV: &str = "HUBU_AGENT_TOKEN";
const AGENT_TOKEN_FILE_ENV: &str = "HUBU_AGENT_TOKEN_FILE";
const DEFAULT_AGENT_TOKEN_FILE: &str = "hubu.agent-token";
const AGENT_TOKEN_PREFIX: &str = "hubu_agent_";
const OWNER_AUTHORITY_REQUIRED_ERROR_CODE: &str = "owner_authority_required";
const OWNER_PRESENCE_REQUIRED_ERROR_CODE: &str = "owner_presence_required";
const APPROVAL_NOT_PENDING_ERROR_CODE: &str = "approval_not_pending";
const OWNER_PRESENCE_GUIDANCE: &str = "each owner action needs the owner credential and the owner's confirmation on the Mac (Touch ID): hubu-server raises one dialog naming that action and holds the request until the owner answers; there is no owner window; send X-Hubu-No-Prompt: 1 to get owner_presence_required instead of a dialog";
/// Retired in v0.3.0. Clients may still send it; the server ignores it.
#[cfg(test)]
const APPROVAL_CAPABILITY_HEADER: &str = "x-hubu-approval-capability";
const SPEND_AUTH_TOKEN_EXPIRED_ERROR_CODE: &str = "spend_auth_token_expired";
const BUDGET_UPDATE_SOURCE: &str = "hubu-api:update-budget-limit";
/// Retired in v0.3.0. Clients may still send it; the server ignores it.
#[cfg(test)]
const RECONCILIATION_CAPABILITY_HEADER: &str = "x-hubu-reconciliation-capability";
const LEASE_CONFIG_ENV: &str = "HUBU_LEASE_CONFIG";
const HTTP_READ_TIMEOUT: StdDuration = StdDuration::from_secs(5);
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;
#[cfg(test)]
const TEST_AUTH_TOKEN: &str = "test-local-auth-token";
#[cfg(test)]
const RETIRED_TEST_TOKEN: &str = "hubu_agent_f81d4fae-7dec-11d0-a765-00a0c91e6bf6";
#[cfg(test)]
const TEST_APPROVAL_TOKEN: &str = "test-human-approval-token";
#[cfg(test)]
const TEST_RECONCILIATION_TOKEN: &str = "test-human-reconciliation-token";
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

type LocalPaymentManager = PaymentManager<MockPaymentRail, SharedSpendAuthorizer>;

pub fn run_server_from_env() -> Result<()> {
    let bind_addr = env::args()
        .nth(1)
        .or_else(|| env::var("HUBU_BIND_ADDR").ok())
        .unwrap_or_else(|| DEFAULT_BIND_ADDR.to_string());
    run_server(&bind_addr)
}

pub fn run_server(bind_addr: &str) -> Result<()> {
    configure_server_logging()?;
    let bootstrap = stack_bootstrap::Hubu::from_stdin().inspect_err(|_| {
        log_event(
            "error",
            "bootstrap_invalid",
            json!({"error_code":"bootstrap_invalid"}),
        );
    })?;
    log_event(
        "info",
        "server_starting",
        json!({
            "bind_addr": bind_addr,
        }),
    );
    let listener =
        TcpListener::bind(bind_addr).with_context(|| format!("bind Hubu server to {bind_addr}"))?;
    let state = ServerState::new(bootstrap)?;
    let _financial_observer =
        financial_observer::FinancialObserver::start(Arc::clone(&state.governance))
            .context("start financial lifecycle observation")?;

    log_event(
        "info",
        "server_listening",
        json!({
            "bind_addr": bind_addr,
            "url": format!("http://{bind_addr}"),
        }),
    );
    let state = Arc::new(state);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                // One thread per connection, so an owner presence dialog that
                // holds its request never blocks other clients. Handlers still
                // run one at a time under `ServerState::dispatch`.
                let state = Arc::clone(&state);
                let spawned = std::thread::Builder::new()
                    .name("hubu-http".to_string())
                    .spawn(move || {
                        if let Err(error) = handle_connection(stream, &state) {
                            log_event(
                                "error",
                                "request_error",
                                json!({
                                    "error": error.to_string(),
                                }),
                            );
                        }
                    });
                if let Err(error) = spawned {
                    log_event(
                        "error",
                        "connection_thread_error",
                        json!({ "error": error.to_string() }),
                    );
                }
            }
            Err(error) => log_event(
                "error",
                "connection_error",
                json!({
                    "error": error.to_string(),
                }),
            ),
        }
    }

    Ok(())
}

fn configure_server_logging() -> Result<()> {
    if let Ok(log_path) = env::var("HUBU_LOG_FILE") {
        configure_file_logging(&log_path)
            .with_context(|| format!("configure Hubu log file at {log_path}"))?;
        log_event(
            "info",
            "log_file_configured",
            json!({
                "path": log_path,
            }),
        );
    }
    Ok(())
}

#[cfg(test)]
static TEST_BOOTSTRAP: std::sync::LazyLock<(Arc<stack_bootstrap::Hubu>, stack_bootstrap::Gongbu)> =
    std::sync::LazyLock::new(|| {
        let (hubu, gongbu) = stack_bootstrap::generate().unwrap();
        (Arc::new(hubu), gongbu)
    });

struct ServerState {
    // Only this run may replay an active grant. Durable claims outlive this
    // cache and can still be finalized, but never mint fresh authority.
    grants: Mutex<HashMap<String, (DateTime<Utc>, SignedGrant)>>,
    bootstrap: Arc<stack_bootstrap::Hubu>,
    auth: LocalAuth,
    users: Mutex<UserManager>,
    registration: Mutex<RegistrationManager>,
    /// Per-agent and registration credentials (HUB-357).
    agent_credentials: Mutex<hubu_core::agent_credential::AgentCredentialManager>,
    spend: Arc<Mutex<SpendManager>>,
    budgets: Mutex<BudgetManager>,
    spending_targets: Mutex<SpendingTargetManager>,
    policies: Mutex<
        HashMap<(UserId, PolicyAssignmentScope), hubu_core::persistence::SelectedSpendPolicy>,
    >,
    governance: Arc<Mutex<SqliteGovernanceRepository>>,
    payment_attempts: Mutex<SqlitePaymentAttemptRepository>,
    payments: Mutex<LocalPaymentManager>,
    lease_config: LeaseConfig,
    /// Owner presence: provider, dialog state and prompt limits (v0.3.0).
    presence: owner_presence::OwnerPresence,
    /// Serializes request handling. Owner prompts run outside it so a dialog
    /// waiting for the owner never blocks other requests.
    dispatch: Mutex<()>,
}

impl ServerState {
    fn new(bootstrap: stack_bootstrap::Hubu) -> Result<Self> {
        Self::initialize(
            env::var("HUBU_DB_PATH").unwrap_or_else(|_| "hubu.sqlite3".to_string()),
            load_lease_config()?,
            Arc::new(bootstrap),
        )
    }

    #[cfg(test)]
    fn new_with_db_path(path: impl AsRef<Path>) -> Result<Self> {
        Self::new_with_db_path_and_lease_config(path, load_lease_config()?)
    }

    #[cfg(test)]
    fn new_with_db_path_and_lease_config(
        path: impl AsRef<Path>,
        lease_config: LeaseConfig,
    ) -> Result<Self> {
        Self::initialize(path, lease_config, TEST_BOOTSTRAP.0.clone())
    }

    fn initialize(
        path: impl AsRef<Path>,
        lease_config: LeaseConfig,
        bootstrap: Arc<stack_bootstrap::Hubu>,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let db_path = path.display().to_string();
        log_event(
            "info",
            "server_state_initializing",
            json!({
                "db_path": db_path,
            }),
        );
        let presence = owner_presence::OwnerPresence::new(default_presence_provider(&path)?);
        let mut governance =
            SqliteGovernanceRepository::open(&path).context("initialize governance store")?;
        let mut users = UserManager::open(&path).context("initialize user store")?;
        let default_user = users.ensure_default_user()?;
        let auth = LocalAuth::new(default_user.id.clone()).context("initialize local API auth")?;
        log_event(
            "info",
            "local_api_auth_configured",
            json!({
                "source": auth.source(),
                "owner_user_id": default_user.id.to_string(),
                "owner_user_pub_id": default_user.pub_id,
            }),
        );
        // The fixture prompts nobody, so scripted runs skip the rate limit
        // unless a proof kit asks for it. Tests set it per test.
        if cfg!(test)
            || (presence.provider_name() == "fixture"
                && env::var(owner_presence::FIXTURE_RATE_LIMIT_ENV).as_deref() != Ok("on"))
        {
            presence.set_rate_limit(None);
        }
        log_event(
            "info",
            "owner_presence_configured",
            json!({ "provider": presence.provider_name() }),
        );
        governance
            .expire_overdue_budget_holds(Utc::now())
            .context("reconcile expired budget holds")?;
        let policy_assignments = governance
            .load_policy_assignments()
            .context("load policy assignments")?;
        let policies = policy_assignments
            .into_iter()
            .map(|assignment| {
                (
                    (assignment.owner_user_id.clone(), assignment.scope.clone()),
                    assignment.into(),
                )
            })
            .collect();
        let spend = Arc::new(Mutex::new(SpendManager::from_records_with_claims(
            governance
                .load_spend_decisions()
                .context("load spend decisions")?,
            governance
                .load_spend_auth_tokens()
                .context("load spend auth tokens")?,
            governance
                .load_executor_claims()
                .context("load executor spend claims")?,
            lease_config.clone(),
        )));
        let budgets = BudgetManager::from_records(
            governance.load_budgets().context("load budgets")?,
            governance
                .load_budget_versions()
                .context("load budget versions")?,
            governance
                .load_budget_balances()
                .context("load budget balances")?,
            governance
                .load_budget_holds()
                .context("load budget holds")?,
        )
        .context("hydrate budget manager")?;
        let spending_targets = SpendingTargetManager::from_records(
            governance
                .load_spending_targets()
                .context("load spending targets")?,
        );
        let authorizer = SharedSpendAuthorizer {
            spend: Arc::clone(&spend),
        };
        let mut payments = PaymentManager::new(
            default_user.id.clone(),
            MockPaymentRail,
            authorizer,
            SqliteLedger::open(&path).context("initialize ledger")?,
        )
        .context("initialize payment manager")?;
        let payment_attempts = SqlitePaymentAttemptRepository::open(&path)
            .context("initialize payment attempt store")?;
        for attempt in payment_attempts
            .list_payment_attempts()
            .context("load payment attempts")?
        {
            payments
                .remember_payment_attempt(attempt.request(), attempt.response())
                .context("hydrate payment idempotency")?;
        }

        let governance = Arc::new(Mutex::new(governance));
        let budgets = budgets.with_repository(Arc::clone(&governance));
        let state = Self {
            grants: Mutex::default(),
            bootstrap,
            auth,
            users: Mutex::new(users),
            registration: Mutex::new(
                RegistrationManager::open(&path).context("initialize agent registration store")?,
            ),
            agent_credentials: Mutex::new(
                hubu_core::agent_credential::AgentCredentialManager::open(&path)
                    .context("initialize agent credential store")?,
            ),
            spend,
            budgets: Mutex::new(budgets),
            spending_targets: Mutex::new(spending_targets),
            policies: Mutex::new(policies),
            governance,
            payment_attempts: Mutex::new(payment_attempts),
            payments: Mutex::new(payments),
            lease_config,
            presence,
            dispatch: Mutex::new(()),
        };
        log_event(
            "info",
            "server_state_initialized",
            json!({
                "db_path": db_path,
                "default_user_id": default_user.id.to_string(),
                "default_user_pub_id": default_user.pub_id,
            }),
        );
        Ok(state)
    }
}

fn load_lease_config() -> Result<LeaseConfig> {
    let config = match env::var(LEASE_CONFIG_ENV) {
        Ok(path) => {
            let contents =
                fs::read_to_string(&path).with_context(|| format!("read lease config `{path}`"))?;
            parse_lease_config(&contents, &path)?
        }
        Err(env::VarError::NotPresent) => LeaseConfig::default(),
        Err(error) => return Err(error).context("read lease config environment variable"),
    };
    config
        .validate()
        .map_err(|error| anyhow!("invalid lease config: {error}"))?;
    Ok(config)
}

fn parse_lease_config(yaml: &str, path: &str) -> Result<LeaseConfig> {
    serde_saphyr::from_str(yaml).with_context(|| format!("parse lease config `{path}`"))
}

/// Local API authority for the current Hubu process.
///
/// This is intentionally a *baseline localhost hardening layer*, not a complete
/// money-grade authorization system. It is still meaningfully better than an
/// unauthenticated localhost API because protected routes reject callers that do
/// not possess the Hubu token, which blocks accidental external exposure, other
/// OS users when file permissions hold, and browser-origin blind writes that
/// cannot attach the bearer token. It also gives the server a concrete
/// authenticated owner instead of trusting a process-wide default user.
///
/// This does **not** defend against a malicious process running as the same OS
/// user that can read `HUBU_AUTH_TOKEN`, read the token file, or control an
/// already-authorized client. Real money movement should add scoped,
/// short-lived capabilities and a durable human approval authority so possession
/// of this local transport token alone is not enough to create budgets, change
/// policies, or settle money.
/// Tests answer every prompt with the fixture provider unless a test installs
/// another one; servers pick the provider from the environment.
fn default_presence_provider(
    #[cfg_attr(test, allow(unused_variables))] path: &Path,
) -> Result<Arc<dyn owner_presence::PresenceProvider>> {
    #[cfg(test)]
    return Ok(Arc::new(owner_presence::FixtureProvider::parse("confirm")?));
    #[cfg(not(test))]
    owner_presence::provider_from_env(path)
}

struct LocalAuth {
    token_hash: String,
    token_source: String,
    retired_agent_hashes: Vec<String>,
    owner_user_id: Mutex<UserId>,
}

impl LocalAuth {
    fn new(owner_user_id: UserId) -> Result<Self> {
        let token = load_local_auth_token()?;
        let retired_agent_hashes = retired_agent_hashes()?;
        let owner_hash = hash_token(&token.value);
        if retired_agent_hashes
            .iter()
            .any(|hash| constant_time_eq(hash.as_bytes(), owner_hash.as_bytes()))
        {
            return Err(anyhow!(
                "Hubu agent credential must be distinct from the owner credential"
            ));
        }
        Ok(Self {
            token_hash: owner_hash,
            token_source: token.source,
            retired_agent_hashes,
            owner_user_id: Mutex::new(owner_user_id),
        })
    }

    fn source(&self) -> &str {
        &self.token_source
    }

    fn is_retired_agent(&self, token: &str) -> bool {
        // Generated v0.3.0 bearers remain recognizable after their file is removed.
        if token
            .strip_prefix(AGENT_TOKEN_PREFIX)
            .is_some_and(|suffix| suffix.parse::<AgentSessionId>().is_ok())
        {
            return true;
        }
        let presented = hash_token(token);
        self.retired_agent_hashes
            .iter()
            .any(|hash| constant_time_eq(presented.as_bytes(), hash.as_bytes()))
    }

    fn owner_user_id(&self) -> Result<UserId> {
        self.owner_user_id
            .lock()
            .map_err(|_| anyhow!("local API auth owner lock poisoned"))
            .map(|owner| owner.clone())
    }

    fn select_owner_user(&self, user_id: &UserId) -> Result<()> {
        *self
            .owner_user_id
            .lock()
            .map_err(|_| anyhow!("local API auth owner lock poisoned"))? = user_id.clone();
        Ok(())
    }
}

struct LoadedLocalAuthToken {
    value: String,
    source: String,
}

fn load_local_auth_token() -> Result<LoadedLocalAuthToken> {
    #[cfg(test)]
    if env::var(AUTH_TOKEN_ENV).is_err() && env::var(AUTH_TOKEN_FILE_ENV).is_err() {
        return Ok(LoadedLocalAuthToken {
            value: TEST_AUTH_TOKEN.to_string(),
            source: "test".to_string(),
        });
    }

    if let Ok(token) = env::var(AUTH_TOKEN_ENV) {
        let token = token.trim().to_string();
        if token.is_empty() {
            return Err(anyhow!("{AUTH_TOKEN_ENV} cannot be empty"));
        }
        return Ok(LoadedLocalAuthToken {
            value: token,
            source: AUTH_TOKEN_ENV.to_string(),
        });
    }

    let path = auth_token_file_path();
    let file_generated = credential_file_is_generated(
        AUTH_TOKEN_FILE_ENV,
        launch_config::AUTH_TOKEN_FILE_GENERATED_ENV,
    );
    match read_token_file(&path) {
        Ok(contents) => {
            let token = contents.trim().to_string();
            if token.is_empty() {
                return Err(anyhow!(
                    "Hubu auth token file `{}` is empty",
                    path.display()
                ));
            }
            if file_generated {
                validate_generated_file_token(&token, "hubu_", &path)?;
            }
            Ok(LoadedLocalAuthToken {
                value: token,
                source: path.display().to_string(),
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !file_generated {
                return Err(anyhow!(
                    "Hubu auth token file `{}` is externally supplied and does not exist",
                    path.display()
                ));
            }
            let token = create_auth_token_file(&path, file_generated)?;
            Ok(LoadedLocalAuthToken {
                value: token,
                source: path.display().to_string(),
            })
        }
        Err(error) => {
            Err(error).with_context(|| format!("read Hubu auth token file `{}`", path.display()))
        }
    }
}

/// Read old operator-supplied values only to reject them, including on public routes.
fn retired_agent_hashes() -> Result<Vec<String>> {
    let mut hashes = Vec::new();
    if let Ok(token) = env::var(AGENT_TOKEN_ENV) {
        if !token.trim().is_empty() {
            hashes.push(hash_token(token.trim()));
        }
    }
    let path = agent_token_file_path();
    match read_token_file(&path) {
        Ok(token) if !token.trim().is_empty() => hashes.push(hash_token(token.trim())),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read retired Hubu agent credential"),
    }
    Ok(hashes)
}

fn auth_token_file_path() -> PathBuf {
    env::var(AUTH_TOKEN_FILE_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_AUTH_TOKEN_FILE))
}

/// `HUBU_AGENT_TOKEN_FILE`, else `hubu.agent-token` beside the owner token
/// file, so a server started with only `HUBU_AUTH_TOKEN_FILE` keeps both
/// credentials together.
fn agent_token_file_path() -> PathBuf {
    if let Ok(path) = env::var(AGENT_TOKEN_FILE_ENV) {
        return PathBuf::from(path);
    }
    match env::var(AUTH_TOKEN_FILE_ENV) {
        Ok(owner) => Path::new(&owner)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(DEFAULT_AGENT_TOKEN_FILE),
        Err(_) => PathBuf::from(DEFAULT_AGENT_TOKEN_FILE),
    }
}

fn credential_file_is_generated(path_env: &str, generated_env: &str) -> bool {
    let path = env::var_os(path_env).map(PathBuf::from);
    let generated = env::var(generated_env).ok();
    credential_file_is_generated_state(path.as_deref(), generated.as_deref())
}

fn credential_file_is_generated_state(path: Option<&Path>, generated: Option<&str>) -> bool {
    match generated {
        Some("1") => true,
        Some("0") => false,
        _ => path.is_none_or(|path| !path.exists()),
    }
}

fn create_auth_token_file(path: &Path, file_generated: bool) -> Result<String> {
    create_token_file(path, "hubu_", file_generated)
}

fn create_token_file(path: &Path, prefix: &str, file_generated: bool) -> Result<String> {
    if !file_generated && !path.exists() {
        return Err(anyhow!(
            "Hubu credential file `{}` is externally supplied and does not exist",
            path.display()
        ));
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create auth token directory `{}`", parent.display()))?;
    }

    let token = format!("{prefix}{}", AgentSessionId::new());
    match publish_new_private_file(path, token.as_bytes()) {
        Ok(true) => Ok(token),
        Ok(false) => {
            let token = read_token_file(path)
                .with_context(|| {
                    format!("read existing Hubu auth token file `{}`", path.display())
                })?
                .trim()
                .to_string();
            if token.is_empty() {
                Err(anyhow!(
                    "Hubu auth token file `{}` is empty",
                    path.display()
                ))
            } else {
                if file_generated {
                    validate_generated_file_token(&token, prefix, path)?;
                }
                Ok(token)
            }
        }
        Err(error) => {
            Err(error).with_context(|| format!("create Hubu auth token file `{}`", path.display()))
        }
    }
}

fn publish_new_private_file(path: &Path, value: &[u8]) -> std::io::Result<bool> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let leaf = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "credential path has no file name",
        )
    })?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        leaf.to_string_lossy(),
        AgentSessionId::new()
    ));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let mut file = options.open(&temporary)?;
        file.write_all(value)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        match fs::hard_link(&temporary, path) {
            Ok(()) => {
                #[cfg(unix)]
                if let Ok(directory) = fs::File::open(parent) {
                    let _ = directory.sync_all();
                }
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    })();
    let _ = fs::remove_file(&temporary);
    result
}

fn validate_generated_file_token(token: &str, prefix: &str, path: &Path) -> Result<()> {
    let valid = token
        .strip_prefix(prefix)
        .is_some_and(|suffix| suffix.parse::<AgentSessionId>().is_ok());
    if !valid {
        return Err(anyhow!(
            "Hubu auth token file `{}` contains incomplete generated credential state",
            path.display()
        ));
    }
    Ok(())
}

fn read_token_file(path: &Path) -> std::io::Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "credential path is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "credential file permissions must exclude group and other access",
            ));
        }
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(contents)
}

fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    format!("{FINGERPRINT_PREFIX}{}", hex_encode(&digest))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    left.iter()
        .zip(right)
        .fold(0_u8, |diff, (left, right)| diff | (left ^ right))
        == 0
}

#[derive(Clone)]
struct SharedSpendAuthorizer {
    spend: Arc<Mutex<SpendManager>>,
}

impl SpendAuthorizationValidator for SharedSpendAuthorizer {
    fn validate_payment_request(
        &self,
        request: &PaymentRequest,
    ) -> Result<hubu_wallet::ValidatedSpendAuthorization, PaymentError> {
        self.spend
            .lock()
            .map_err(|_| PaymentError::AuthorizationRejected {
                reason: "spend manager lock poisoned".to_string(),
            })?
            .validate_auth_token_for_payment(&SpendPaymentValidationRequest {
                spend_auth_token_id: request.spend_auth_token_id.clone(),
                owner_user_id: request.owner_user_id.clone(),
                agent_id: request.agent_id.clone(),
                agent_account_id: request.agent_account_id.clone(),
                amount: Amount::from_legacy_cents(request.amount_cents).map_err(|_| {
                    PaymentError::AuthorizationRejected {
                        reason: "payment amount exceeds the accounting range".to_string(),
                    }
                })?,
                currency: request.currency,
                merchant: request.merchant.clone(),
                execution_scope: request.execution_scope.clone(),
                task_id: request.task_id.clone(),
            })
            .map(|validation| hubu_wallet::ValidatedSpendAuthorization {
                spend_auth_token_id: request.spend_auth_token_id.clone(),
                owner_user_id: validation.owner_user_id,
            })
            .map_err(|error| PaymentError::AuthorizationRejected {
                reason: error.to_string(),
            })
    }

    fn mark_token_used(
        &mut self,
        token_id: &SpendAuthTokenId,
        payment_id: &hubu_common::ids::PaymentId,
    ) -> Result<(), PaymentError> {
        self.spend
            .lock()
            .map_err(|_| PaymentError::AuthorizationRejected {
                reason: "spend manager lock poisoned".to_string(),
            })?
            .mark_auth_token_used(token_id, payment_id.clone())
            .map_err(|error| PaymentError::AuthorizationRejected {
                reason: error.to_string(),
            })
    }
}

const REGISTRATION_PROTOCOL_VERSION: &str = "hubu-agent-registration-v1";
const FINGERPRINT_PREFIX: &str = "sha256:";

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum RegisterAgentHttpRequest {
    Envelope(RegistrationEnvelope),
    Simple(SimpleRegisterAgentHttpRequest),
}

#[derive(Debug, Serialize, Deserialize)]
struct SimpleRegisterAgentHttpRequest {
    name: String,
    version: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct RegistrationEnvelope {
    protocol_version: String,
    identity: RegistrationPayloadWithFingerprint,
    version: RegistrationPayloadWithFingerprint,
    review: Option<RegistrationReview>,
    signature: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RegistrationPayloadWithFingerprint {
    payload: Value,
    fingerprint: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct RegistrationReview {
    display_name: Option<String>,
    description: Option<String>,
}

#[derive(Debug, Serialize)]
struct RegisterAgentHttpResponse {
    user_id: String,
    agent_id: String,
    agent_pub_id: String,
    version_id: String,
    account_id: String,
    /// `created` for a new identity, `reused` for an existing identity
    /// fingerprint, or `alias` when it resolved through an owner rename.
    identity_resolution: &'static str,
    /// `pending` until the owner confirms, then `active`; absent for an agent
    /// that has no credential of its own (HUB-357).
    #[serde(skip_serializing_if = "Option::is_none")]
    credential_status: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<agent_identity::RegistrationWarningHttpResponse>,
}

#[derive(Debug, Serialize)]
struct CurrentUserHttpResponse {
    user_id: String,
    username: Option<String>,
    display_name: String,
    email: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InitHttpRequest {
    username: Option<String>,
    display_name: Option<String>,
    email: Option<String>,
}

#[derive(Debug, Serialize)]
struct InitHttpResponse {
    user_id: String,
    username: Option<String>,
    display_name: String,
}

#[derive(Debug, Serialize)]
struct UserListHttpResponse {
    users: Vec<UserHttpResponse>,
}

#[derive(Debug, Serialize)]
struct UserHttpResponse {
    user_id: String,
    username: Option<String>,
    display_name: String,
    email: Option<String>,
    status: String,
    current: bool,
    created_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddPolicyHttpRequest {
    agent_id: Option<String>,
    /// Single-spend limit of the starter policy as a decimal string ("5.00").
    daily_limit: Option<String>,
    policy_yaml: Option<String>,
    display_name: Option<String>,
    declarative_key: Option<String>,
    expected_revision: Option<u64>,
    expected_hash: Option<String>,
    source: Option<String>,
}

#[derive(Debug, Serialize)]
struct AddPolicyHttpResponse {
    scope: String,
    agent_id: Option<String>,
    policy_id: String,
    declarative_key: String,
    display_name: String,
    revision: u64,
    payload_hash: String,
    policy_version: String,
    default_decision: String,
    changed: bool,
    assignment_changed: bool,
    /// Non-blocking authoring warnings, such as sub-cent amount caps.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct PolicyListHttpResponse {
    policies: Vec<PolicyHttpResponse>,
}

#[derive(Debug, Serialize)]
struct PolicyHttpResponse {
    scope: String,
    agent_id: Option<String>,
    policy_id: String,
    declarative_key: String,
    display_name: String,
    revision: u64,
    payload_hash: String,
    policy_version: String,
    default_decision: String,
    rules: usize,
    attached_at: String,
    updated_at: String,
}

#[derive(Debug, Serialize)]
struct AgentListHttpResponse {
    agents: Vec<AgentHttpResponse>,
}

#[derive(Debug, Serialize)]
struct AgentHttpResponse {
    harness: String,
    /// The registered role, or the display name for an agent registered
    /// without one (`hubu init codex` with no `--agent`).
    role: String,
    /// The role the agent registered with; absent when it registered without
    /// one, so clients can tell a real role from the display-name fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    configured_role: Option<String>,
    agent_id: String,
    display_name: String,
    description: Option<String>,
    owner_user_id: String,
    owner_username: Option<String>,
    agent_type: String,
    status: String,
    account_id: String,
    account_status: String,
    /// `pending`, `active`, `revoked` or `expired`; absent for an agent with
    /// no credential of its own (HUB-357).
    #[serde(skip_serializing_if = "Option::is_none")]
    credential_status: Option<&'static str>,
    created_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBudgetHttpRequest {
    #[serde(default)]
    amount: Option<String>,
    /// Budget currency (`usd` when omitted). Budgets are per currency.
    currency: Option<String>,
    agent_id: Option<String>,
    starting_at: Option<String>,
    ending_before: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BudgetIdHttpRequest {
    budget_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBudgetLimitHttpRequest {
    #[serde(default)]
    amount_limit: Option<String>,
    expected_revision: i64,
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetSpendingTargetHttpRequest {
    #[serde(default)]
    amount: Option<String>,
    starting_at: Option<String>,
    ending_before: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpendingTargetIdHttpRequest {
    target_id: String,
}

#[derive(Debug, Serialize)]
struct CreateBudgetHttpResponse {
    budget: BudgetHttpResponse,
    spending_target_warnings: Vec<SpendingTargetWarningHttpResponse>,
}

#[derive(Debug, Serialize)]
struct RevokeBudgetHttpResponse {
    budget: BudgetHttpResponse,
}

#[derive(Debug, Serialize)]
struct UpdateBudgetLimitHttpResponse {
    applied_version: BudgetVersionHttpResponse,
    current_budget: BudgetHttpResponse,
    idempotent_replay: bool,
    spending_target_warnings: Vec<SpendingTargetWarningHttpResponse>,
}

#[derive(Debug, Serialize)]
struct BudgetVersionHistoryHttpResponse {
    current_budget: BudgetHttpResponse,
    versions: Vec<BudgetVersionHttpResponse>,
}

#[derive(Debug, Serialize)]
struct ListBudgetsHttpResponse {
    budgets: Vec<BudgetHttpResponse>,
}

#[derive(Debug, Serialize)]
struct SetSpendingTargetHttpResponse {
    target: SpendingTargetHttpResponse,
}

#[derive(Debug, Serialize)]
struct ListSpendingTargetsHttpResponse {
    targets: Vec<SpendingTargetHttpResponse>,
}

#[derive(Debug, Serialize)]
struct RevokeSpendingTargetHttpResponse {
    target: SpendingTargetHttpResponse,
}

/// An exact amount: `units` of 10^-`scale` of `currency`, as an integer
/// string, plus an adaptive human-readable `display`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct MoneyHttpResponse {
    units: String,
    scale: u32,
    currency: String,
    display: String,
}

impl MoneyHttpResponse {
    fn new(amount: Amount, currency: Currency) -> Self {
        Self::new_wide(i128::from(amount.units()), currency)
    }

    fn new_wide(units: i128, currency: Currency) -> Self {
        let magnitude = units.unsigned_abs();
        let per_major = 10_u128.pow(hubu_common::money::ACCOUNTING_SCALE);
        let fraction = format!("{:06}", magnitude % per_major);
        let fraction = fraction.trim_end_matches('0');
        let sign = if units < 0 { "-" } else { "" };
        Self {
            units: units.to_string(),
            scale: hubu_common::money::ACCOUNTING_SCALE,
            currency: currency.to_string(),
            display: format!("{sign}{}.{fraction:0<2}", magnitude / per_major),
        }
    }
}

#[derive(Debug, Serialize)]
struct BudgetHttpResponse {
    budget_id: String,
    agent_id: String,
    current_version_id: String,
    current_revision: u64,
    amount_limit: MoneyHttpResponse,
    currency: String,
    starting_at: String,
    ending_before: Option<String>,
    status: String,
    consumed_amount: MoneyHttpResponse,
    frozen_amount: MoneyHttpResponse,
    remaining_amount: MoneyHttpResponse,
}

#[derive(Debug, Serialize)]
struct BudgetVersionHttpResponse {
    version_id: String,
    revision: u64,
    predecessor_version_id: Option<String>,
    predecessor_revision: Option<u64>,
    amount_limit: MoneyHttpResponse,
    effective_at: String,
    actor: String,
    source: String,
    reason: Option<String>,
    request_fingerprint: String,
    created_at: String,
}

#[derive(Debug, thiserror::Error)]
enum BudgetVersionHttpError {
    #[error("budget update amount must be positive")]
    InvalidAmount,
    #[error("budget update expected_revision must be at least 1")]
    InvalidRevision,
    #[error("budget not found")]
    NotFound,
    #[error(transparent)]
    Update(#[from] BudgetLimitUpdateError),
    #[error("budget version history failed: {0}")]
    ReadInternal(#[source] anyhow::Error),
    #[error("budget update failed: {0}")]
    UpdateInternal(#[source] anyhow::Error),
}

#[derive(Debug, Serialize)]
struct SpendingTargetHttpResponse {
    target_id: String,
    target_amount: MoneyHttpResponse,
    allocated_amount: MoneyHttpResponse,
    exceeded_by: MoneyHttpResponse,
    is_exceeded: bool,
    currency: String,
    starting_at: String,
    ending_before: Option<String>,
    status: String,
}

#[derive(Debug, Serialize)]
struct SpendingTargetWarningHttpResponse {
    target_id: String,
    target_amount: MoneyHttpResponse,
    allocated_amount: MoneyHttpResponse,
    exceeded_by: MoneyHttpResponse,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpendHttpRequest {
    operation_key: Option<String>,
    agent_id: Option<String>,
    account_id: Option<String>,

    #[serde(default)]
    amount: Option<String>,
    #[serde(default)]
    currency: Option<String>,
    reason: String,
    #[serde(default)]
    task_id: FieldPresence<String>,
    merchant: Option<String>,
    #[serde(default)]
    execution_scope: Option<ExecutionScopeSelector>,
    lease_profile: Option<String>,
}

#[derive(Debug, Default)]
enum FieldPresence<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<'de, T> Deserialize<'de> for FieldPresence<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => Self::Value(value),
            None => Self::Null,
        })
    }
}

#[derive(Debug, Serialize)]
struct SpendHttpResponse {
    operation_key: String,
    task_id: Option<String>,
    reason: String,
    account_id: String,
    agent_id: String,
    decision_id: String,
    decision: String,
    reasons: Vec<String>,
    scope_inputs: SpendScopeInputsHttpResponse,
    policy_decision: PolicyDecisionHttpResponse,
    approval: Option<SpendApprovalHttpResponse>,
    auth_token_id: Option<String>,
    execution_scope: Option<ExecutionScope>,
    lease_profile: String,
    authorization_expires_at: Option<String>,
    budget_hold: Option<BudgetHoldHttpResponse>,
    payment: Option<PaymentHttpResponse>,
    revision: u64,
    idempotent_replay: bool,
    retry_guidance: SpendRetryGuidance,
    attempt_history: Vec<SpendAttemptAuditRecord>,
}

#[derive(Debug, Serialize)]
struct SpendApprovalHttpResponse {
    approval_request_id: String,
    status: String,
    review: SpendApprovalReviewHttpResponse,
}

#[derive(Debug, Serialize)]
struct SpendApprovalReviewHttpResponse {
    operation_key: String,
    account_id: String,
    agent_id: String,
    amount: MoneyHttpResponse,
    currency: String,
    merchant: Option<String>,
    execution_scope: Option<ExecutionScope>,
    lease_profile: String,
    reason: String,
    policy_summary: String,
    policy_reasons: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveSpendApprovalHttpRequest {
    approval_request_id: String,
    decision: HumanApprovalHttpDecision,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HumanApprovalHttpDecision {
    Approve,
    Deny,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum SpendScopeInputSource {
    Supplied,
    Inferred,
    Omitted,
}

#[derive(Debug, Serialize)]
struct SpendScopeInputHttpResponse<T> {
    source: SpendScopeInputSource,
    value: Option<T>,
}

#[derive(Debug, Serialize)]
struct SpendScopeInputsHttpResponse {
    amount_minor: SpendScopeInputHttpResponse<i64>,
    currency: SpendScopeInputHttpResponse<String>,
    merchant: SpendScopeInputHttpResponse<String>,
    provider: SpendScopeInputHttpResponse<String>,
    executor: SpendScopeInputHttpResponse<String>,
    capability: SpendScopeInputHttpResponse<String>,
    billing_merchant: SpendScopeInputHttpResponse<String>,
    /// Present only for schema-v2 execution scopes.
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<SpendScopeInputHttpResponse<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_size: Option<SpendScopeInputHttpResponse<String>>,
}

#[derive(Debug, Serialize)]
struct PolicyDecisionHttpResponse {
    summary: String,
    decisive_conditions: Vec<PolicyConditionHttpResponse>,
}

#[derive(Debug, Serialize)]
struct PolicyConditionHttpResponse {
    rule_id: String,
    effect: String,
    matched: bool,
    condition: String,
}

#[derive(Debug, Deserialize)]
struct ExecutorSpendHttpRequest {
    #[serde(default)]
    contract_version: Option<String>,
    /// Optional assertion of the authorization's currency. Hubu always uses
    /// the authoritative currency and rejects a mismatching assertion.
    #[serde(default)]
    currency: Option<String>,
    spend_auth_token_id: String,
    agent_id: Option<String>,
    account_id: Option<String>,
    /// v5: the exact authorized amount with an explicit scale.
    #[serde(default)]
    amount: Option<ExecutorAmountHttpRequest>,
    /// v4.4: the authorization rounded up to a whole cent.
    #[serde(default)]
    amount_cents: Option<i64>,
    merchant: Option<String>,
    execution_scope: Option<ExecutionScope>,
    task_id: Option<String>,
}

/// A v5 executor amount: `units` of 10^-`scale` of `currency`. Executors
/// may echo the money object resolve returned, so its informational
/// `display` is accepted and ignored.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutorAmountHttpRequest {
    units: String,
    #[serde(default)]
    scale: Option<u32>,
    currency: String,
    #[serde(default, rename = "display")]
    _display: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct ExecutorWireAmount {
    amount: Amount,
    currency: Currency,
}

impl ExecutorSpendHttpRequest {
    fn wire_amount(&self) -> Result<ExecutorWireAmount> {
        match self.contract_version.as_deref() {
            Some(EXECUTOR_CONTRACT) => {
                if self.amount_cents.is_some() {
                    return Err(anyhow!(
                        "{EXECUTOR_CONTRACT} executor requests send the exact amount object, not amount_cents"
                    ));
                }
                let amount = self.amount.as_ref().ok_or_else(|| {
                    anyhow!(
                        "{EXECUTOR_CONTRACT} executor requests must include amount {{units, scale, currency}}"
                    )
                })?;
                let scale = amount
                    .scale
                    .ok_or_else(|| anyhow!("executor amount.scale is required"))?;
                if scale != ACCOUNTING_SCALE {
                    return Err(anyhow!(
                        "executor amount.scale must be {ACCOUNTING_SCALE}; got {scale}"
                    ));
                }
                let units = amount.units.as_str();
                if units.is_empty() || !units.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(anyhow!(
                        "executor amount.units must be a non-negative integer string"
                    ));
                }
                let units = units
                    .parse::<i64>()
                    .map_err(|_| anyhow!("executor amount.units is out of range"))?;
                if units == 0 {
                    return Err(anyhow!("executor spend amount must be positive"));
                }
                let currency = amount
                    .currency
                    .trim()
                    .to_ascii_lowercase()
                    .parse::<Currency>()
                    .map_err(|error| anyhow!(error))?;
                Ok(ExecutorWireAmount {
                    amount: Amount::from_units(units),
                    currency,
                })
            }
            None => Err(anyhow!(
                "executor request requires contract_version {EXECUTOR_CONTRACT}"
            )),
            Some(other) => Err(anyhow!(
                "unsupported executor contract_version {other:?}; supported versions: {}",
                SUPPORTED_EXECUTOR_CONTRACTS.join(", ")
            )),
        }
    }

    /// The request as Hubu echoes it for an authorization it already holds.
    fn authoritative(
        decision: &hubu_core::spend::SpendDecisionRecord,
        spend_auth_token_id: String,
        agent_id: String,
        account_id: String,
    ) -> Self {
        Self {
            contract_version: Some(EXECUTOR_CONTRACT.into()),
            currency: Some(decision.request.currency.to_string()),
            spend_auth_token_id,
            agent_id: Some(agent_id),
            account_id: Some(account_id),
            amount: Some(ExecutorAmountHttpRequest {
                units: decision.request.amount.units().to_string(),
                scale: Some(ACCOUNTING_SCALE),
                currency: decision.request.currency.to_string(),
                _display: None,
            }),
            amount_cents: None,
            merchant: decision.request.merchant.clone(),
            execution_scope: decision.request.execution_scope.clone(),
            task_id: decision.request.task_id.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutorSpendResolveHttpRequest {
    spend_auth_token_id: String,
}

#[derive(Debug, Deserialize)]
struct ExecutorSpendClaimHttpRequest {
    target: Option<String>,
    cost_hash: Option<String>,
    #[serde(flatten)]
    spend: ExecutorSpendHttpRequest,
}

#[derive(Debug)]
enum ExecutorSpendFinalizationHttpRequest {
    Executor(ExecutorSpendFinalizeHttpRequest),
    Reconciliation(ExecutorClaimReconciliationHttpRequest),
}

#[derive(Debug)]
struct ExecutorSpendFinalizeHttpRequest {
    identity: ExecutorFinalizationIdentity,
    receipt: Option<SpendExecutorSettlementReceipt>,
}

/// How an executor names the claim it settles or releases.
#[derive(Debug)]
enum ExecutorFinalizationIdentity {
    /// The claim Hubu returned. An executor that lost the claim response
    /// recovers it by replaying the identical claim.
    Claim(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutorSpendClaimFinalizeHttpRequest {
    claim_id: String,
    receipt: Option<SpendExecutorSettlementReceipt>,
}

/// Retired v4.3 executor identity fields, recognized only to reject them.
const LEGACY_FINALIZATION_FIELDS: [&str; 3] =
    ["operation_key", "executor_execution_id", "agent_id"];
const CLAIM_FINALIZATION_FIELDS: [&str; 1] = ["claim_id"];
const RECONCILIATION_FINALIZATION_FIELDS: [&str; 2] = ["provider_reference", "evidence"];

impl ExecutorSpendFinalizationHttpRequest {
    /// Classify a settle/release body by its identity fields so a mixed or
    /// incomplete request gets an actionable error instead of a generic
    /// "did not match any variant" deserialization failure.
    fn parse(body: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(body)?;
        let object = value
            .as_object()
            .ok_or_else(|| anyhow!("executor finalization request must be a JSON object"))?;
        let has_any = |fields: &[&str]| fields.iter().any(|field| object.contains_key(*field));
        let legacy = has_any(&LEGACY_FINALIZATION_FIELDS);
        let claim = has_any(&CLAIM_FINALIZATION_FIELDS);
        if has_any(&RECONCILIATION_FINALIZATION_FIELDS) {
            if legacy || object.contains_key("spend_auth_token_id") {
                return Err(anyhow!(
                    "executor and human reconciliation request fields must not be mixed"
                ));
            }
            return Ok(Self::Reconciliation(serde_json::from_value(value)?));
        }
        if object.contains_key("spend_auth_token_id") {
            return Err(anyhow!(
                "executor finalization is identified by claim_id; to recover a lost claim_id, replay the identical claim with the same spend_auth_token_id"
            ));
        }
        match (legacy, claim) {
            (true, _) => Err(anyhow!(
                "{EXECUTOR_CONTRACT} finalization is identified by claim_id; the retired v4.3 identity fields agent_id and operation_key are no longer accepted"
            )),
            (false, true) => {
                let request: ExecutorSpendClaimFinalizeHttpRequest =
                    serde_json::from_value(value)?;
                Ok(Self::Executor(ExecutorSpendFinalizeHttpRequest {
                    identity: ExecutorFinalizationIdentity::Claim(request.claim_id),
                    receipt: request.receipt,
                }))
            }
            (false, false) => Err(anyhow!("executor finalization requires claim_id")),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutorClaimReconciliationHttpRequest {
    claim_id: String,
    provider_reference: String,
    evidence: String,
    receipt: Option<SpendExecutorSettlementReceipt>,
}

#[derive(Debug, Serialize)]
struct ExecutorSpendHttpResponse {
    reason: String,
    spend_auth_token_id: String,
    decision_id: String,
    account_id: String,
    agent_id: String,
    /// The exact authorized amount (v5).
    amount: MoneyHttpResponse,
    /// The authorization rounded up to a whole cent (v4.4).
    amount_cents: i64,
    currency: String,
    merchant: Option<String>,
    execution_scope: Option<ExecutionScope>,
    task_id: Option<String>,
    lease_profile: String,
    status: String,
    expires_at: String,
    budget_hold: BudgetHoldHttpResponse,
}

#[derive(Debug, Serialize)]
struct ExecutorSpendClaimHttpResponse {
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    signed: Option<SignedGrant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    poll_inspection: Option<grant::SignedPollInspection>,
    claim_id: String,
    lease_profile: String,
    status: String,
    claimed_at: String,
    claim_expires_at: String,
    finalized_at: Option<String>,
    settlement_id: Option<String>,
    reconciliation_required: bool,
    reconciliation_outcome: Option<String>,
    provider_reference: Option<String>,
    evidence: Option<String>,
    reconciled_at: Option<String>,
    reconciled_by_user_id: Option<String>,
    spend: ExecutorSpendHttpResponse,
}

#[derive(Debug, Serialize)]
struct ExecutorClaimsHttpResponse {
    claims: Vec<ExecutorSpendClaimHttpResponse>,
}

#[derive(Debug, Serialize)]
struct ExecutorSpendSettlementHttpResponse {
    settlement_id: String,
    claim_id: String,
    status: String,
    receipt: ExecutorSpendSettlementReceiptHttpResponse,
    spend: ExecutorSpendHttpResponse,
}

#[derive(Debug, Serialize)]
struct ExecutorSpendSettlementReceiptHttpResponse {
    authorized_max: MoneyHttpResponse,
    budget_charge: MoneyHttpResponse,
    released_amount: MoneyHttpResponse,
    overrun_amount: MoneyHttpResponse,

    /// Compatibility settlement amount; consult cost_basis.
    actual_vendor_cost: SpendExecutorVendorCost,
    settlement_amount: SpendExecutorVendorCost,
    cost_basis: hubu_core::spend::SettlementCostBasis,
    provider_actual_cost: Option<SpendExecutorVendorCost>,
    /// v4.3 compatibility projection of the conservative budget charge.
    currency: String,
    provider_request_id: String,
    price_model_snapshot: Value,
    artifact_reference: String,
    created_at: String,
}

#[derive(Debug, Serialize)]
struct BudgetHoldHttpResponse {
    hold_id: String,
    budget_id: String,
    status: String,
    amount: MoneyHttpResponse,
    consumed_amount: MoneyHttpResponse,
    frozen_amount: MoneyHttpResponse,
    remaining_amount: MoneyHttpResponse,
}

#[derive(Debug, Serialize)]
struct PaymentHttpResponse {
    payment_id: String,
    owner_user_id: String,
    owner_user_name: String,
    account_id: String,
    status: String,
    ledger_transaction_id: Option<String>,
    rail_reference: Option<String>,
    failure_reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct LedgerHttpResponse {
    transactions: Vec<LedgerTransactionHttpResponse>,
}

#[derive(Debug, Serialize)]
struct LedgerTransactionHttpResponse {
    id: String,
    owner_user_id: String,
    owner_user_name: String,
    external_ref: Option<String>,
    description: String,
    created_at: String,
    entries: Vec<LedgerEntryHttpResponse>,
}

#[derive(Debug, Serialize)]
struct LedgerEntryHttpResponse {
    id: String,
    owner_user_id: String,
    owner_user_name: String,
    account_id: String,
    direction: String,
    amount: MoneyHttpResponse,
    currency: String,
}

fn handle_connection(mut stream: TcpStream, state: &ServerState) -> Result<()> {
    let started_at = Instant::now();
    let request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let raw = zeroize::Zeroizing::new(read_http_request(
        &mut stream,
        started_at + HTTP_READ_TIMEOUT,
    )?);
    if raw.is_empty() {
        log_event(
            "debug",
            "http_empty_request",
            json!({
                "request_id": request_id,
            }),
        );
        return Ok(());
    }

    let (request, invalid_governance_query) = match parse_request(&raw) {
        Ok(request) => (request, false),
        Err(error) => {
            let error = error.downcast::<governance::InvalidQueryRequest>()?;
            (error.request, true)
        }
    };
    drop(raw);
    let operational_probe = is_operational_probe(&request);
    if !operational_probe {
        log_event(
            "info",
            "http_request_started",
            json!({
                "request_id": request_id,
                "method": request.method,
                "path": request.path,
                "body_bytes": request.body.len(),
            }),
        );
    }
    let method = request.method.clone();
    let path = request.path.clone();
    let response = if invalid_governance_query {
        governance::reject_parsed_query(&request, state)
    } else {
        route(request, state)
    };
    let status = response.status;
    write_response(&mut stream, response)
        .with_context(|| format!("write response for request {request_id}"))?;
    if operational_probe {
        if !(200..300).contains(&status) {
            log_event(
                "warn",
                "http_probe_failed",
                json!({
                    "request_id": request_id,
                    "method": method,
                    "path": path,
                    "status": status,
                    "elapsed_ms": started_at.elapsed().as_millis(),
                }),
            );
        }
    } else {
        log_event(
            "info",
            "http_request_finished",
            json!({
                "request_id": request_id,
                "method": method,
                "path": path,
                "status": status,
                "elapsed_ms": started_at.elapsed().as_millis(),
            }),
        );
    }
    Ok(())
}

fn is_operational_probe(request: &HttpRequest) -> bool {
    // Successful credential probes return only readiness. Authentication and
    // failure diagnostics still apply to the marked executor route.
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/health" | "/version") => true,
        ("GET", "/spend/executor/reconciliation") => {
            request.query.len() == 1
                && request.query.get("operational_probe").map(String::as_str)
                    == Some("gongbu_credential_check")
        }
        _ => false,
    }
}

fn read_http_request(stream: &mut TcpStream, deadline: Instant) -> Result<String> {
    read_http_request_with_guard(stream, |stream| {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| anyhow!("HTTP request read deadline exceeded"))?;
        stream
            .set_read_timeout(Some(remaining))
            .context("set remaining HTTP request read timeout")
    })
}

fn read_http_request_with_guard<R: Read>(
    reader: &mut R,
    mut prepare_read: impl FnMut(&mut R) -> Result<()>,
) -> Result<String> {
    let mut raw = Vec::new();
    let mut chunk = zeroize::Zeroizing::new([0_u8; 8192]);
    let header_end = loop {
        if let Some(boundary) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = boundary + 4;
            if header_end > MAX_HTTP_HEADER_BYTES {
                return Err(anyhow!("HTTP request headers exceed size limit"));
            }
            break header_end;
        }
        if raw.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(anyhow!("HTTP request headers exceed size limit"));
        }

        prepare_read(reader)?;
        let bytes_read = reader.read(&mut *chunk)?;
        if bytes_read == 0 {
            if raw.is_empty() {
                return Ok(String::new());
            }
            return Err(anyhow!("incomplete HTTP request headers"));
        }
        raw.extend_from_slice(&chunk[..bytes_read]);
    };

    let head = std::str::from_utf8(&raw[..header_end - 4])
        .context("HTTP request headers are not valid UTF-8")?;
    let content_length = declared_content_length(head)?;
    if content_length > MAX_HTTP_BODY_BYTES {
        return Err(anyhow!("HTTP request body exceeds size limit"));
    }

    let request_len = header_end + content_length;
    while raw.len() < request_len {
        prepare_read(reader)?;
        let remaining = request_len - raw.len();
        let read_capacity = remaining.min(chunk.len());
        let bytes_read = reader
            .read(&mut chunk[..read_capacity])
            .context("read HTTP request body")?;
        if bytes_read == 0 {
            return Err(anyhow!("incomplete HTTP request body"));
        }
        raw.extend_from_slice(&chunk[..bytes_read]);
    }
    raw.truncate(request_len);
    String::from_utf8(raw).context("HTTP request is not valid UTF-8")
}

fn declared_content_length(head: &str) -> Result<usize> {
    let mut content_length = None;
    for line in head.split("\r\n").skip(1) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| anyhow!("malformed HTTP header"))?;
        if name.trim().eq_ignore_ascii_case("transfer-encoding") {
            return Err(anyhow!("Transfer-Encoding is not supported"));
        }
        if name.trim().eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(anyhow!("duplicate Content-Length header"));
            }
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .context("invalid Content-Length header")?,
            );
        }
    }
    Ok(content_length.unwrap_or(0))
}

/// Runs one request's handler under the dispatch lock.
fn dispatch_route(request: HttpRequest, state: &ServerState, scope: &ReadScope) -> HttpResponse {
    let _dispatch = lock_dispatch(state);
    dispatch_route_locked(request, state, scope, None, None)
}

fn lock_dispatch(state: &ServerState) -> std::sync::MutexGuard<'_, ()> {
    match state.dispatch.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Runs one request's handler. The caller holds the dispatch lock.
fn dispatch_route_locked(
    request: HttpRequest,
    state: &ServerState,
    scope: &ReadScope,
    delegated_policy_id: Option<&str>,
    session_id: Option<String>,
) -> HttpResponse {
    let request_now = Utc::now();
    let budget_versions_public_id = budget_versions_public_id(&request.path).map(str::to_string);
    let result = match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/agents") => {
            list_agents_for_scope(state, scope, query_flag(&request, "all")).map(to_json)
        }
        ("GET", "/policies") => list_policies(state, scope).map(to_json),
        ("GET", "/policies/show") => inspect_policy(&request, state, scope, false),
        ("GET", "/budgets") => {
            list_budgets_at(state, scope, query_flag(&request, "all"), request_now).map(to_json)
        }
        ("GET", "/spend/approval") => get_spend_approval(
            request.query.get("approval_request_id").map(String::as_str),
            scope,
            state,
        )
        .map(to_json),
        ("GET", "/owner/presence") => Ok(state.presence.status()),
        ("GET", "/ledger") => list_ledger(state, scope).map(to_json),
        ("GET", "/watch") => history::watch(&request, scope, state),
        ("GET", "/ledger/transactions") => history::ledger(&request, scope, state),
        ("GET", "/ledger/summary") => history::spend_summary(&request, scope, state),
        ("GET", "/spend/authorizations") => {
            history::authorization_records(&request, scope, state, false)
        }
        ("GET", "/spend/authorizations/show") => {
            history::authorization_records(&request, scope, state, true)
        }
        // An account-bound credential can reach only the reads above. New reads
        // enter below this boundary until their scope is explicitly wired in.
        ("GET", _) if matches!(scope, ReadScope::Account { .. }) => {
            return owner_authority_required_response(&request);
        }
        ("GET", "/health") => Ok(json!({ "status": "ok" })),
        ("GET", "/version") => serde_json::to_value(build_info())
            .map(|mut version| {
                version["executor_receipt_cost_basis_v1"] = json!(true);
                version
            })
            .map_err(Into::into),
        ("GET", "/registration/guidance")
        | ("GET", "/.well-known/hubu-agent-registration.json") => Ok(registration_guidance()),
        ("GET", "/user") => current_user(state).map(to_json),
        ("GET", "/users") => list_users(state).map(to_json),
        ("POST", "/init") => init(request.body, state).map(to_json),
        ("POST", "/user/spending-target") => set_spending_target(request.body, state).map(to_json),
        ("GET", "/user/spending-target") => {
            list_spending_targets(state, query_flag(&request, "all")).map(to_json)
        }
        ("POST", "/user/spending-target/revoke") => {
            revoke_spending_target(request.body, state).map(to_json)
        }
        ("POST", "/agents/register") => register_agent(request.body, state).map(to_json),
        ("POST", agent_credentials::REGISTRATION_CREDENTIALS_ROUTE) => {
            agent_credentials::record_registration_credential(&request.body, state)
        }
        ("POST", agent_credentials::AGENT_CONFIRM_ROUTE) => {
            agent_credentials::confirm_agents(&request.body, state)
        }
        ("POST", agent_credentials::AGENT_CREDENTIAL_REVOKE_ROUTE) => {
            agent_credentials::revoke_credential(&request.body, state)
        }
        ("POST", agent_credentials::AGENT_CREDENTIAL_ROTATE_ROUTE) => {
            agent_credentials::rotate_credential(&request.body, state)
        }
        ("POST", agent_identity::AGENT_RENAME_ROUTE) => {
            return agent_identity::rename_agent_http(&request.body, state);
        }
        ("GET", agent_identity::AGENT_IDENTITY_HISTORY_ROUTE) => {
            agent_identity::agent_identity_history(&request, state)
        }
        ("GET", "/policies/export") => inspect_policy(&request, state, scope, true),
        ("GET", "/policies/history") => policy_history(&request, state, scope),
        ("GET", "/policies/diff") => policy_diff(&request, state, scope),
        ("POST", "/policies") => {
            apply_policy_request(request.body, state, delegated_policy_id).map(to_json)
        }
        ("POST", "/budgets") => create_budget_at(request.body, state, request_now).map(to_json),
        ("POST", "/budgets/revoke") => revoke_budget(request.body, state).map(to_json),
        ("POST", _) if budget_versions_public_id.is_some() => update_budget_limit_at(
            budget_versions_public_id
                .as_deref()
                .expect("guard requires a parsed budget id"),
            request.body,
            state,
            request_now,
        )
        .map(to_json)
        .map_err(anyhow::Error::new),
        ("GET", _) if budget_versions_public_id.is_some() => budget_version_history_at(
            budget_versions_public_id
                .as_deref()
                .expect("guard requires a parsed budget id"),
            state,
            request_now,
        )
        .map(to_json)
        .map_err(anyhow::Error::new),
        ("POST", "/spend/authorize") => {
            authorize_spend_at(request.body, state, request_now, session_id).map(to_json)
        }
        ("POST", "/spend/approval/resolve") => {
            resolve_spend_approval_at(request.body, state, request_now).map(to_json)
        }
        ("GET", "/governance/owner-presence") => owner_presence_records(&request, state),
        ("GET", "/governance/overrides") => governance_overrides::list(state),
        ("POST", "/governance/overrides") => governance_overrides::set(&request.body, state),
        ("GET", "/spend/executor/guidance") | ("GET", "/.well-known/hubu-spend-executor.json") => {
            Ok(spend_executor_guidance(state))
        }
        ("POST", "/spend/executor/validate") => {
            validate_executor_spend(request.body, state).map(to_json)
        }
        ("POST", "/spend/executor/resolve") => {
            resolve_executor_spend(request.body, state).map(to_json)
        }
        ("POST", "/spend/executor/claim") => claim_executor_spend(request.body, state).map(to_json),
        ("POST", "/spend/void") => {
            use hubu_core::persistence::AuthorizationVoidError::{
                UnknownAuthorization, UnknownOperation,
            };
            void_unclaimed_authorization(request.body, state).map_err(|error| {
                if matches!(scope, ReadScope::Account { .. })
                    && matches!(
                        error.downcast_ref(),
                        Some(UnknownAuthorization | UnknownOperation)
                    )
                {
                    AuthorizationNotFound.into()
                } else {
                    error
                }
            })
        }
        ("GET", "/spend/executor/claim")
            if request.query.contains_key("poll_nonce")
                || request.query.contains_key("operation_hash") =>
        {
            inspect_executor_poll(&request.query, state).map(to_json)
        }
        ("GET", "/spend/claims/show") | ("GET", "/spend/executor/claim") => {
            get_executor_claim(request.query.get("claim_id").map(String::as_str), state)
                .map(to_json)
        }
        ("GET", "/spend/claims/reconciliation") | ("GET", "/spend/executor/reconciliation") => {
            list_executor_claims_requiring_reconciliation(state).map(to_json)
        }
        ("POST", "/spend/executor/settle") => finalize_executor_spend(request.body, state, true),
        ("POST", "/spend/executor/release") => finalize_executor_spend(request.body, state, false),
        ("POST", "/spend") => spend_at(request.body, state, request_now, session_id).map(to_json),
        ("GET", _) if governance::is_read_path(&request.path) => {
            return governance::read(&request, state);
        }
        _ => Err(anyhow!("no route for {} {}", request.method, request.path)),
    };

    match result {
        Ok(body) => HttpResponse { status: 200, body },
        Err(error) => handler_error_response(&request.method, &request.path, error),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("authorization not found")]
struct AuthorizationNotFound;

/// The response for an error a route handler returned.
fn handler_error_response(method: &str, path: &str, error: anyhow::Error) -> HttpResponse {
    log_event(
        "warn",
        "http_request_rejected",
        json!({
            "method": method,
            "path": path,
            "error": error.to_string(),
        }),
    );
    if error.is::<AuthorizationNotFound>() {
        return HttpResponse {
            status: 404,
            body: json!({"error": error.to_string()}),
        };
    }
    if let Some(response) = budget_version_error_response(&error) {
        return response;
    }
    if let Some(response) = registration_error_response(&error) {
        return response;
    }
    if let Some(response) = agent_credentials::credential_refusal_response(&error) {
        return response;
    }
    if matches!(
        error.downcast_ref::<hubu_core::persistence::AuthorizationVoidError>(),
        Some(
            hubu_core::persistence::AuthorizationVoidError::ClaimedOrUsed
                | hubu_core::persistence::AuthorizationVoidError::RevokedOrFinalized
        )
    ) {
        return HttpResponse {
            status: 409,
            body: json!({"error":error.to_string(),"error_code":"authorization_not_voidable"}),
        };
    }
    let message = error.to_string();
    let (status, retry_guidance) = spend_retry_error_response(&error);
    let mut body = json!({ "error": message, "retry_guidance": retry_guidance });
    if let Some(error_code) = spend_http_error_code(&error) {
        body["error_code"] = json!(error_code);
    }
    HttpResponse { status, body }
}

/// Structured responses for registration name conflicts (HUB-251).
fn registration_error_response(error: &anyhow::Error) -> Option<HttpResponse> {
    match error.downcast_ref::<hubu_core::registration::RegistrationError>()? {
        hubu_core::registration::RegistrationError::DisplayNameConflict {
            existing_agent_id,
            display_name,
        } => Some(HttpResponse {
            status: 409,
            body: json!({
                "error": error.to_string(),
                "error_code": "display_name_conflict",
                "details": {
                    "existing_agent_id": existing_agent_id,
                    "existing_display_name": display_name,
                },
                "retry_guidance": {
                    "action": "choose_different_name",
                    "message": "agent names are unique per owner (trimmed, case-insensitive); choose a different name or re-register the existing agent with its identical identity"
                },
            }),
        }),
        hubu_core::registration::RegistrationError::AgentNameReserved => Some(HttpResponse {
            status: 409,
            body: json!({
                "error": error.to_string(),
                "error_code": "agent_name_reserved",
                "retry_guidance": {
                    "action": "choose_different_name",
                    "message": "this name is a previous name of another agent of this owner and stays reserved for it"
                },
            }),
        }),
        _ => None,
    }
}

fn budget_versions_public_id(path: &str) -> Option<&str> {
    let remainder = path.strip_prefix("/budgets/")?;
    let (budget_public_id, suffix) = remainder.split_once('/')?;
    (!budget_public_id.is_empty() && suffix == "versions").then_some(budget_public_id)
}

fn is_valid_public_budget_id(budget_public_id: &str) -> bool {
    let Some(suffix) = budget_public_id.strip_prefix("bgt_") else {
        return false;
    };
    const PUBLIC_SUFFIX_ALPHABET: &str = "0123456789abcdefghjkmnpqrstvwxyz";
    suffix.len() == 12
        && suffix
            .chars()
            .all(|character| PUBLIC_SUFFIX_ALPHABET.contains(character))
}

fn budget_version_error_response(error: &anyhow::Error) -> Option<HttpResponse> {
    let error = error.downcast_ref::<BudgetVersionHttpError>()?;
    let response = match error {
        BudgetVersionHttpError::InvalidAmount => budget_error_response(
            400,
            "budget update amount must be positive",
            "budget_update_invalid_amount",
            None,
            None,
        ),
        BudgetVersionHttpError::InvalidRevision => budget_error_response(
            400,
            "budget update expected_revision must be at least 1",
            "budget_update_invalid_revision",
            None,
            None,
        ),
        BudgetVersionHttpError::NotFound => {
            budget_error_response(404, "budget not found", "budget_not_found", None, None)
        }
        BudgetVersionHttpError::Update(BudgetLimitUpdateError::Append(error)) => match error {
            BudgetUpdateError::AmountLimitMustBePositive => budget_error_response(
                400,
                "budget update amount must be positive",
                "budget_update_invalid_amount",
                None,
                None,
            ),
            BudgetUpdateError::ExpectedRevisionMustBePositive => budget_error_response(
                400,
                "budget update expected_revision must be at least 1",
                "budget_update_invalid_revision",
                None,
                None,
            ),
            BudgetUpdateError::UnknownBudget => {
                budget_error_response(404, "budget not found", "budget_not_found", None, None)
            }
            BudgetUpdateError::RevisionConflict {
                expected_revision,
                current_revision,
            } => budget_error_response(
                409,
                "budget revision conflict",
                "budget_revision_conflict",
                Some(json!({
                    "expected_revision": expected_revision,
                    "current_revision": current_revision,
                })),
                Some(json!({
                    "action": "refresh_budget_history",
                    "message": "fetch and review the current budget version history before issuing a new update intent"
                })),
            ),
            BudgetUpdateError::BudgetRevoked => budget_error_response(
                409,
                "revoked budget cannot be updated",
                "budget_revoked",
                None,
                None,
            ),
            BudgetUpdateError::BudgetExpired => budget_error_response(
                409,
                "expired budget cannot be updated",
                "budget_expired",
                None,
                None,
            ),
            BudgetUpdateError::LimitBelowCommitted {
                requested_amount,
                committed_amount,
            } => budget_error_response(
                422,
                "budget limit is below committed usage",
                "budget_limit_below_committed",
                Some(
                    json!({"requested_amount": requested_amount.display(), "committed_amount": committed_amount.display()}),
                ),
                Some(json!({
                    "action": "increase_limit_to_committed_usage",
                    "message": "choose a total budget limit at least as large as committed usage"
                })),
            ),
            BudgetUpdateError::MissingActor
            | BudgetUpdateError::MissingSource
            | BudgetUpdateError::Storage(_) => budget_update_storage_error_response(),
        },
        BudgetVersionHttpError::ReadInternal(_) => budget_error_response(
            500,
            "budget version history could not be loaded",
            "budget_update_storage_error",
            None,
            None,
        ),
        BudgetVersionHttpError::UpdateInternal(_) => budget_update_storage_error_response(),
    };
    Some(response)
}

fn budget_update_storage_error_response() -> HttpResponse {
    budget_error_response(
        500,
        "budget update could not be completed",
        "budget_update_storage_error",
        None,
        Some(json!({
            "action": "retry_exactly",
            "message": "retry with the same budget_id, expected_revision, amount_limit, and reason after an ambiguous outcome"
        })),
    )
}

fn budget_error_response(
    status: u16,
    message: &str,
    error_code: &str,
    details: Option<Value>,
    retry_guidance: Option<Value>,
) -> HttpResponse {
    let mut body = json!({
        "error": message,
        "error_code": error_code,
    });
    if let Some(details) = details {
        body["details"] = details;
    }
    if let Some(retry_guidance) = retry_guidance {
        body["retry_guidance"] = retry_guidance;
    }
    HttpResponse { status, body }
}

fn spend_http_error_code(error: &anyhow::Error) -> Option<&'static str> {
    match error.downcast_ref::<SpendApprovalError>() {
        Some(SpendApprovalError::Payment(PaymentError::AuthorizationRejected { reason }))
            if reason == &hubu_core::spend::SpendError::ExpiredSpendAuthToken.to_string() =>
        {
            Some(SPEND_AUTH_TOKEN_EXPIRED_ERROR_CODE)
        }
        _ => None,
    }
}

fn spend_retry_error_response(error: &anyhow::Error) -> (u16, Option<Value>) {
    match error.downcast_ref::<SpendApprovalError>() {
        Some(SpendApprovalError::ChangedScopeRetryRejected { operation_key }) => (
            409,
            Some(json!({
                "action": "create_new_operation",
                "operation_key": operation_key,
                "message": "an attempt is pending, allowed, or side-effect-capable; create a new logical operation key"
            })),
        ),
        Some(SpendApprovalError::PendingExactReplay { operation_key }) => (
            409,
            Some(json!({
                "action": "replay_exactly",
                "operation_key": operation_key,
                "message": "replay this exact scope after the pending authorization completes"
            })),
        ),
        _ => (400, None),
    }
}

/// Which local credential presented a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredentialClass {
    Executor,
    Owner,
    Agent,
    /// Reads registration context and submits registrations.
    Registration,
}

impl CredentialClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Executor => "executor",
            Self::Agent => "agent",
            Self::Registration => "registration",
        }
    }
}

/// The credential class a protected route requires (v0.3.0 spec, section 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteAccess {
    /// The agent allowlist: reachable by the agent credential and the owner.
    Agent,
    /// Reads the two owner fields needed to prepare a registration.
    RegistrationContext,
    /// Owner bearer only: owner reads and tightening writes. Needs no owner
    /// window and never prompts.
    OwnerBearer,
    /// Owner bearer plus the owner's confirmation of this action. The default for any
    /// route without a declaration.
    OwnerAction,
    /// Only the per-start Gongbu credential. Human reconciliation is an OwnerAction.
    Executor,
}

impl RouteAccess {
    fn admits(self, class: CredentialClass) -> bool {
        match (self, class) {
            (Self::Executor, CredentialClass::Executor) => true,
            (Self::Executor, _) | (_, CredentialClass::Executor) => false,
            (_, CredentialClass::Owner) => true,
            (Self::Agent, CredentialClass::Agent | CredentialClass::Registration)
            | (Self::RegistrationContext, CredentialClass::Registration) => true,
            _ => false,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::RegistrationContext => "registration_context",
            Self::OwnerBearer => "owner_bearer",
            Self::OwnerAction => "owner_action",
            Self::Executor => "executor",
        }
    }
}

const OWNER_PRESENCE_RECORDS_ROUTE: &str = "/governance/owner-presence";

/// Route access declarations, one per protected route in [`route`]. A route
/// missing from this table is an owner action (the strictest class); the
/// `every_route_declares_its_credential_class` test fails until a new route is
/// declared here. Two routes are refined by their body in
/// [`effective_route_access`]: an approval `deny` is tightening, and settle or
/// release with an executor body stays on the executor class.
const ROUTE_ACCESS: &[(&str, &str, RouteAccess)] = &[
    // Agent allowlist (v0.3.0).
    ("POST", "/spend/authorize", RouteAccess::Agent),
    ("POST", "/spend", RouteAccess::Agent),
    ("POST", "/spend/void", RouteAccess::Agent),
    ("GET", "/spend/approval", RouteAccess::Agent),
    ("POST", "/spend/approval/prompt", RouteAccess::Agent),
    ("GET", "/budgets", RouteAccess::Agent),
    ("GET", "/ledger", RouteAccess::Agent),
    ("GET", "/ledger/transactions", RouteAccess::Agent),
    ("GET", "/ledger/summary", RouteAccess::Agent),
    ("GET", "/spend/authorizations", RouteAccess::Agent),
    ("GET", "/spend/authorizations/show", RouteAccess::Agent),
    ("GET", "/watch", RouteAccess::Agent),
    ("GET", "/agents", RouteAccess::Agent),
    ("GET", "/policies", RouteAccess::Agent),
    ("GET", "/policies/show", RouteAccess::Agent),
    // A registration that brings a credential stays pending until confirmation.
    ("POST", "/agents/register", RouteAccess::Agent),
    ("POST", "/agents/sessions", RouteAccess::Agent),
    ("POST", "/agents/sessions/end", RouteAccess::Agent),
    ("GET", "/owner/presence", RouteAccess::Agent),
    (
        "GET",
        "/registration/owner",
        RouteAccess::RegistrationContext,
    ),
    // Owner reads.
    ("GET", "/user", RouteAccess::OwnerBearer),
    ("GET", "/users", RouteAccess::OwnerBearer),
    ("GET", "/user/spending-target", RouteAccess::OwnerBearer),
    (
        "GET",
        agent_identity::AGENT_IDENTITY_HISTORY_ROUTE,
        RouteAccess::OwnerBearer,
    ),
    ("GET", "/policies/export", RouteAccess::OwnerBearer),
    ("GET", "/policies/history", RouteAccess::OwnerBearer),
    ("GET", "/policies/diff", RouteAccess::OwnerBearer),
    (
        "GET",
        "/budgets/{budget_id}/versions",
        RouteAccess::OwnerBearer,
    ),
    ("GET", "/governance/summary", RouteAccess::OwnerBearer),
    ("GET", "/governance/overrides", RouteAccess::OwnerBearer),
    ("GET", "/governance/records", RouteAccess::OwnerBearer),
    (
        "GET",
        "/governance/records/{record_id}",
        RouteAccess::OwnerBearer,
    ),
    (
        "GET",
        OWNER_PRESENCE_RECORDS_ROUTE,
        RouteAccess::OwnerBearer,
    ),
    // Records the hash of a registration credential minted by `hubu init`.
    // It grants no spend authority: what it registers waits for the owner.
    (
        "POST",
        agent_credentials::REGISTRATION_CREDENTIALS_ROUTE,
        RouteAccess::OwnerBearer,
    ),
    // Tightening writes: they only remove authority.
    ("POST", "/budgets/revoke", RouteAccess::OwnerBearer),
    (
        "POST",
        "/user/spending-target/revoke",
        RouteAccess::OwnerBearer,
    ),
    // Owner actions.
    ("POST", "/init", RouteAccess::OwnerAction),
    (
        "POST",
        agent_credentials::AGENT_CONFIRM_ROUTE,
        RouteAccess::OwnerAction,
    ),
    (
        "POST",
        agent_credentials::AGENT_CREDENTIAL_REVOKE_ROUTE,
        RouteAccess::OwnerAction,
    ),
    (
        "POST",
        agent_credentials::AGENT_CREDENTIAL_ROTATE_ROUTE,
        RouteAccess::OwnerAction,
    ),
    ("POST", "/governance/overrides", RouteAccess::OwnerAction),
    ("POST", "/user/spending-target", RouteAccess::OwnerAction),
    (
        "POST",
        agent_identity::AGENT_RENAME_ROUTE,
        RouteAccess::OwnerAction,
    ),
    ("POST", "/policies", RouteAccess::OwnerAction),
    ("POST", "/budgets", RouteAccess::OwnerAction),
    (
        "POST",
        "/budgets/{budget_id}/versions",
        RouteAccess::OwnerAction,
    ),
    // `decision: deny` is lowered to OwnerBearer by its body.
    ("POST", "/spend/approval/resolve", RouteAccess::OwnerAction),
    // Executor routes keep the shared owner bearer until v0.3.2. Settle and
    // release with a reconciliation body are raised to OwnerAction.
    ("GET", "/spend/claims/show", RouteAccess::OwnerBearer),
    (
        "GET",
        "/spend/claims/reconciliation",
        RouteAccess::OwnerBearer,
    ),
    ("POST", "/spend/executor/validate", RouteAccess::Executor),
    ("POST", "/spend/executor/resolve", RouteAccess::Executor),
    ("POST", "/spend/executor/claim", RouteAccess::Executor),
    ("GET", "/spend/executor/claim", RouteAccess::Executor),
    (
        "GET",
        "/spend/executor/reconciliation",
        RouteAccess::Executor,
    ),
    ("POST", "/spend/executor/settle", RouteAccess::Executor),
    ("POST", "/spend/executor/release", RouteAccess::Executor),
];

/// The declared access for a protected route; undeclared routes are owner
/// actions.
fn route_access(method: &str, path: &str) -> RouteAccess {
    let pattern = if budget_versions_public_id(path).is_some() {
        "/budgets/{budget_id}/versions"
    } else if path.starts_with("/governance/records/") {
        "/governance/records/{record_id}"
    } else {
        path
    };
    ROUTE_ACCESS
        .iter()
        .find(|(declared_method, declared_path, _)| {
            *declared_method == method && *declared_path == pattern
        })
        .map_or(RouteAccess::OwnerAction, |(_, _, access)| *access)
}

/// The declared access refined by the request body (spec section 4).
fn effective_route_access(request: &HttpRequest) -> RouteAccess {
    let declared = route_access(&request.method, &request.path);
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/spend/approval/resolve") => {
            match serde_json::from_str::<ResolveSpendApprovalHttpRequest>(&request.body) {
                Ok(ResolveSpendApprovalHttpRequest {
                    decision: HumanApprovalHttpDecision::Deny,
                    ..
                }) => RouteAccess::OwnerBearer,
                _ => declared,
            }
        }
        ("POST", "/spend/executor/settle" | "/spend/executor/release") => {
            match ExecutorSpendFinalizationHttpRequest::parse(&request.body) {
                Ok(ExecutorSpendFinalizationHttpRequest::Reconciliation(_)) => {
                    RouteAccess::OwnerAction
                }
                _ => declared,
            }
        }
        _ => declared,
    }
}

fn owner_authority_required_response(request: &HttpRequest) -> HttpResponse {
    HttpResponse {
        status: 403,
        body: json!({
            "error": format!(
                "{} {} requires the owner credential; the agent credential cannot perform owner actions",
                request.method, request.path
            ),
            "error_code": OWNER_AUTHORITY_REQUIRED_ERROR_CODE,
            "retry_guidance": {
                "action": "ask_owner",
                "message": "do not retry with the agent credential; ask the owner to perform this action"
            },
        }),
    }
}

fn is_public_route(request: &HttpRequest) -> bool {
    matches!(
        (request.method.as_str(), request.path.as_str()),
        ("GET", "/health")
            | ("GET", "/version")
            | ("GET", "/registration/guidance")
            | ("GET", "/.well-known/hubu-agent-registration.json")
            | ("GET", "/spend/executor/guidance")
            | ("GET", "/.well-known/hubu-spend-executor.json")
    )
}

fn executor_refusal() -> agent_credentials::CredentialRefusal {
    agent_credentials::CredentialRefusal {
        status: 401,
        error_code: "executor_credential_invalid",
        action: "ask_owner",
        message: "invalid executor credential. Report to the owner and do not retry another way"
            .into(),
    }
}

fn retired_shared_response(request: &HttpRequest, state: &ServerState) -> Option<HttpResponse> {
    if request
        .headers
        .get("authorization")
        .and_then(|header| header.split_once(' '))
        .is_some_and(|(scheme, token)| {
            scheme.eq_ignore_ascii_case("bearer") && state.auth.is_retired_agent(token.trim())
        })
    {
        return Some(agent_credentials::CredentialRefusal::retired_shared().response());
    }
    None
}

// Defense in depth around the bearer token: require JSON POSTs, reject browser
// origins, and keep protected traffic on loopback hosts. These checks reduce
// common localhost attack paths, but the token remains the actual local
// capability and should not be treated as human approval for real-money flows.
fn authenticate_request(
    request: &HttpRequest,
    state: &ServerState,
) -> Result<agent_credentials::Principal> {
    if request.headers.contains_key("origin") {
        return Err(anyhow!(
            "browser-origin requests are not accepted by the Hubu local API"
        ));
    }

    if request.method == "POST" {
        let content_type = request
            .headers
            .get("content-type")
            .ok_or_else(|| anyhow!("POST requests require Content-Type: application/json"))?;
        if !content_type
            .split(';')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
        {
            return Err(anyhow!(
                "POST requests require Content-Type: application/json"
            ));
        }
    }

    if let Some(host) = request.headers.get("host") {
        let host = host.trim();
        let is_loopback = host == "localhost"
            || host.starts_with("localhost:")
            || host == "127.0.0.1"
            || host.starts_with("127.0.0.1:")
            || host == "::1"
            || host == "[::1]"
            || host.starts_with("[::1]:");
        if !is_loopback {
            return Err(anyhow!("Hubu local API only accepts loopback Host headers"));
        }
    }

    if effective_route_access(request) == RouteAccess::Executor {
        if request
            .headers
            .get("authorization")
            .and_then(|h| h.split_once(' '))
            .is_some_and(|(scheme, token)| {
                scheme.eq_ignore_ascii_case("hubu-executor") && state.bootstrap.accepts(token)
            })
        {
            return Ok(agent_credentials::Principal {
                class: CredentialClass::Executor,
                agent: None,
                registration: None,
            });
        }
        return Err(executor_refusal().into());
    }

    let authorization = request
        .headers
        .get("authorization")
        .ok_or_else(|| anyhow!("missing authorization bearer token"))?;
    let (scheme, token) = authorization
        .split_once(' ')
        .ok_or_else(|| anyhow!("invalid authorization bearer token"))?;
    if !scheme.eq_ignore_ascii_case("bearer") || token.trim().is_empty() {
        return Err(anyhow!("invalid authorization bearer token"));
    }
    let token = token.trim();
    if constant_time_eq(
        hash_token(token).as_bytes(),
        state.auth.token_hash.as_bytes(),
    ) {
        Ok(agent_credentials::Principal::owner())
    } else {
        agent_credentials::resolve_principal(token, state)
    }
}

fn spend_executor_guidance(state: &ServerState) -> Value {
    json!({
        "protocol_version": EXECUTOR_CONTRACT,
        "executor_authentication": "Authorization: Hubu-Executor <per-start secret>. Only the managed Gongbu receives this credential.",
        "owner_claim_views": ["GET /spend/claims/show?claim_id=CLAIM_ID", "GET /spend/claims/reconciliation"],
        "supported_protocol_versions": SUPPORTED_EXECUTOR_CONTRACTS,
        "amounts": {
            "accounting_scale": ACCOUNTING_SCALE,
            "currencies": ["usd", "usdc"],
            "exact": "an amount object {units, scale, currency}: units is an integer string of 10^-scale of currency; executors send scale 6 and never use floating point",
            "contract_version": format!("validate and claim requests send contract_version \"{EXECUTOR_CONTRACT}\" with the exact amount that resolve returned"),
            "legacy": "missing or earlier versions are rejected",
            "rejected": [
                "a missing or unsupported amount.scale",
                "an unknown contract_version",
                "amount_cents together with the exact amount",
                "an exact amount or currency that differs from the authorization"
            ],
            "responses": "executor responses carry the exact amount object and the amount_cents projection for every contract version"
        },
        "role_boundary": {
            "hubu": [
                "register agents and owners",
                "evaluate policy",
                "reserve one agent-budget hold per spend decision",
                "exclusively claim executor spend authorization",
                "settle actual vendor cost and release unused authorization, or release the full reserved budget"
            ],
            "executor": [
                "hold vendor credentials outside Hubu",
                "perform work such as model calls or API operations",
                "claim authorization before vendor work and finalize the claim afterward"
            ]
        },
        "executor_flow": [
            "platform supplies one stable operation_key and requests POST /spend/authorize with merchant, task scope, and lease_profile",
            "Hubu durably records the authorization record under the agent-scoped operation_key",
            "when policy returns needs_approval, the client shows approval.review to the human and resolves the approval_request_id as approve or deny before continuing",
            "agent sends the spend_auth_token_id and execution intent to an executor",
            "executor resolves the authoritative authorization through POST /spend/executor/resolve and independently verifies its derived price and scope",
            "executor calls POST /spend/executor/claim with the spend_auth_token_id before irreversible work; Hubu derives the operation from the stored decision",
            "executor performs work with its own credentials",
            "executor settles by claim_id with a provider receipt after successful irreversible work, or releases by claim_id before work is performed; it never sends operation_key or agent_id"
        ],
        "routes": {
            "guidance": [
                "GET /spend/executor/guidance",
                "GET /.well-known/hubu-spend-executor.json"
            ],
            "claim": "POST /spend/executor/claim",
            "claim_status": "GET /spend/executor/claim?claim_id=CLAIM_ID",
            "poll_inspection": "GET /spend/executor/claim?claim_id=CLAIM_ID&poll_nonce=HEX16&operation_hash=HEX32",
            "validate": "POST /spend/executor/validate",
            "resolve": "POST /spend/executor/resolve",
            "approval_status": "GET /spend/approval?approval_request_id=DECISION_ID",
            "approval_resolve": "POST /spend/approval/resolve",
            "settle": "POST /spend/executor/settle",
            "release": "POST /spend/executor/release",
            "void_unclaimed": "POST /spend/void",
            "reconciliation_queue": "GET /spend/executor/reconciliation",
            "reconcile_vendor_billed": "POST /spend/executor/settle",
            "reconcile_vendor_did_not_bill": "POST /spend/executor/release"
        },
        "void_unclaimed_request": {
            "caller": "trusted router",
            "required": ["spend_auth_token_id", "account_id", "operation_key"],
            "reason": "executor_rejected_before_claim",
            "rules": [
                "requires the backend bearer and the private operation key bound to this account and authorization; never exposed as an agent-facing MCP tool",
                "void and claim are mutually exclusive in one SQLite write transaction",
                "void requires an unused, unrevoked token with no claim and a frozen hold; exact void replay is idempotent",
                "no charge or ledger posting is created",
                "timeouts, ambiguous dispatch and retry exhaustion never justify voiding"
            ]
        },
        "operation_key_policy": {
            "responsibility": "agent platform or orchestrator, not the autonomous model",
            "namespace": [
                "agent_id",
                "operation_key"
            ],
            "generation": {
                "preferred": "reuse the platform's durable tool-call, run-step, or operation id with a platform prefix",
                "fallback": "the platform adapter generates and persists an opaque operation key before the first authorization attempt",
                "comparison": "case-sensitive after trimming surrounding whitespace"
            },
            "persistence": [
                "Hubu is the authoritative store for authorization record state under the agent-scoped operation_key",
                "the client must reuse its stable operation_key for every authorization retry; executors claim by spend_auth_token_id and finalize by claim_id instead",
                "do not rely on model conversation memory for the operation_key"
            ],
            "prohibited": [
                "ask the autonomous model to invent the operation_key",
                "derive operation_key from mutable spend fields such as amount or merchant",
                "reuse one operation_key for different logical work by the same agent",
                "change scope when retry guidance says replay_exactly",
                "reuse a blocked key when retry guidance says create_new_operation"
            ],
            "corrected_scope_retry": {
                "admission": "only after every prior attempt is terminally denied and no token, approval, hold, claim, dispatch, payment, or settlement side effect exists",
                "authority": "an immediate SQLite transaction, not the process-local manager mutex",
                "attempts": "immutable monotonic revisions under the stable operation key",
                "actions": [
                    "reuse_operation_key",
                    "replay_exactly",
                    "create_new_operation"
                ]
            }
        },
        "authorization_request": {
            "required": [
                "operation_key",
                "account_id",
                "amount (exact decimal string, at most 6 decimal places)",
                "reason"
            ],
            "optional": [
                "currency (usd or usdc; defaults to usd)",
                "task_id",
                "execution_scope",
                "merchant (legacy only)",
                "lease_profile"
            ],
            "task_id_compatibility": "missing maps reason into task_id for legacy clients; explicit null omits task correlation; an explicit string is preserved independently"
        },
        "human_approval": {
            "statuses": ["pending", "approved", "denied"],
            "approval_request_id": "the immutable spend decision id returned by needs_approval",
            "review": "show the complete approval.review object before asking the human to approve or deny",
            "resolve": "approve needs the owner credential and a fresh owner confirmation on the Mac (Touch ID) for each approval; deny needs the owner credential only; approval reserves budget but never invokes a provider",
            "owner_presence": OWNER_PRESENCE_GUIDANCE,
            "agent_prompt": "after the owner says yes in the conversation, an agent may call POST /spend/approval/prompt with approval_request_id; hubu-server raises the approval dialog and only the owner's confirmation approves",
            "retry": "replay the exact authorization request or read approval status to recover the durable result"
        },
        "validate_request": {
            "required": ["spend_auth_token_id", "account_id", "contract_version", "amount.units", "amount.scale", "amount.currency"],
            "rejected": ["operation_key", "agent_id"],
            "note": "read-only scope inspection; it never authorizes irreversible work"
        },
        "claim_request": {
            "required": [
                "spend_auth_token_id",
                "account_id",
                "contract_version",
                "amount.units",
                "amount.scale",
                "amount.currency", "target", "cost_hash"
            ],
            "grant": "hubu-claim-grant/v1 with a hex Ed25519 signature over compact, recursively sorted JSON. Verify before provider access. Only this run's active claim can return a grant.",
            "optional": [
                "currency (assertion only; must equal the authorization's currency)",
                "execution_scope",
                "merchant (legacy only)",
                "task_id (compatibility assertion only; Hubu uses the authorization snapshot)"
            ],
            "rejected": ["operation_key", "agent_id"],
            "currency": "the authorization's currency, usd or usdc; budgets are per currency"
        },
        "settle_request": {
            "identity": "claim_id",
            "rejected": ["spend_auth_token_id", "operation_key", "agent_id"],
            "required": [
                "receipt.actual_vendor_cost.amount",
                "receipt.actual_vendor_cost.scale",
                "receipt.actual_vendor_cost.currency",
                "receipt.provider_request_id",
                "receipt.price_model_snapshot",
                "receipt.artifact_reference"
            ],
            "optional": ["receipt.cost_basis (provider_reported, catalog_usage, frozen_quote, or legacy_unspecified)"],
            "settlement_provenance": "actual_vendor_cost is the compatibility settlement amount; response settlement_amount and cost_basis distinguish it from nullable provider_actual_cost",
            "legacy_v4_3_input": "receipt.actual_vendor_cost_cents maps exactly to amount with scale 2 and usd; price_model_snapshot remains the complete immutable JSON snapshot",
            "settlement_response": "actual_vendor_cost preserves the exact settlement decimal; budget_charge is a micro-unit money object; cost_basis identifies its provenance"
        },
        "release_request": {
            "identity": "claim_id",
            "rejected": ["spend_auth_token_id", "operation_key", "agent_id", "receipt"]
        },
        "reconciliation_request": {
            "required": [
                "claim_id",
                "provider_reference",
                "evidence"
            ],
            "vendor_billed_required": [
                "receipt.actual_vendor_cost.amount",
                "receipt.actual_vendor_cost.scale",
                "receipt.actual_vendor_cost.currency",
                "receipt.provider_request_id",
                "receipt.price_model_snapshot",
                "receipt.artifact_reference"
            ],
            "routes": {
                "vendor_billed": "POST /spend/executor/settle",
                "vendor_did_not_bill": "POST /spend/executor/release"
            },
            "human_gate": {
                "requirement": "Reconciliation is an owner action: it needs the owner credential and the owner's confirmation of that claim on the Mac.",
                "owner_presence": OWNER_PRESENCE_GUIDANCE
            }
        },
        "lease": &state.lease_config,
        "scope_rules": [
            "operation_key is platform-assigned, immutable, and scoped to the authorized agent; authorization retries must use the same spend scope",
            "task_id is an optional trusted external correlation and reason is independent human-readable authorization context; neither must equal operation_key",
            "Hubu resolves task_id and reason from the authorization snapshot for executor and reconciliation evidence; a supplied executor task_id is only a compatibility assertion and must match",
            "account_id, the exact amount and currency, complete canonical execution_scope, and legacy merchant must match the original authorized spend",
            "typed execution_scope identifiers resolve against Hubu's trusted catalog; unknown or ambiguous identifiers are rejected",
            "provider, executor, capability, and billing_merchant are independently policy-addressable stable identities",
            "execution_scope schema_version 2 adds the target model and requested image_size; both are policy-addressable and the executor rejects an authorization whose values differ from the execution it runs",
            "lease_profile is selected during authorization and cannot be changed by the executor",
            "the spend auth token must be unexpired, unused, unrevoked, and unclaimed when a new claim starts",
            "authorization retries with the same operation_key and claim retries with the same spend_auth_token_id return stored authorization record state, including terminal state",
            "claiming moves the associated budget hold from frozen to claimed and extends it to claim_expires_at",
            "an active claim remains finalizable after the original authorization expires",
            "Hubu does not accept vendor API keys or model/provider payloads in this protocol",
            "executor route responses never include the private operation_key; executors identify work by spend_auth_token_id, claim_id, and the public decision_id"
        ],
        "settlement_rules": [
            "settle only after the executor has performed irreversible billable work",
            "release only before irreversible billable work has occurred",
            "settlement atomically persists the immutable exact provider cost and full frozen pricing snapshot, marks the claim settled and token used, consumes the cost rounded up to the budget's micro-unit (scale 6), and releases the authorization remainder",
            "actual vendor cost is an integer major-unit decimal with scale at most 18 in the hold's own currency; Hubu never uses floating point and rounds only digits beyond scale 6 up",
            "normal settlement rejects a conservative budget charge above the authorized maximum; human vendor-billed reconciliation records an already-incurred overrun explicitly",
            "an identical settlement retry returns the original settlement_id and receipt without consuming budget twice; a changed receipt is rejected",
            "finalization resolves by claim_id; an executor that lost the claim response replays the identical claim, which returns the existing claim even after the authorization expires",
            "claim expiry is evaluated once when the settlement transaction starts",
            "release atomically marks the claim released and token revoked while returning the reserved amount",
            "settle and release serialize so the first terminal finalization wins",
            "expired claims keep their holds claimed for reconciliation instead of automatically releasing",
            "claim status lookup reports reconciliation_required once a claimed lease expires",
            "only expired claimed leases enter the reconciliation queue",
            "the normal API bearer token cannot authorize reconciliation",
            "a human-confirmed vendor_billed resolution settles the hold; vendor_did_not_bill releases it",
            "each reconciliation stores the provider reference, evidence, resolving user, outcome, and timestamp"
        ],
        "execution_scope_schema_version": EXECUTION_SCOPE_SCHEMA_VERSION,
        "execution_scope_schema_versions": [EXECUTION_SCOPE_SCHEMA_VERSION, EXECUTION_SCOPE_TARGET_SCHEMA_VERSION],
        "execution_scope_catalog": trusted_execution_scope_catalog(),
        "legacy_merchant": "accepted for migration and normalized to an explicit legacy-unresolved scope; new clients should send execution_scope"
    })
}

fn registration_guidance() -> Value {
    json!({
        "protocol_version": "hubu-agent-registration-v1",
        "fingerprint": {
            "algorithm": "sha256",
            "encoding": "hex",
            "prefix": "sha256:",
            "canonicalization": "canonical_json_v1"
        },
        "signature_policy": "not_supported",
        "human_inputs": [
            {
                "name": "agent_name",
                "required": true,
                "prompt": "Agent name",
                "default_strategy": "workspace_or_runtime_name"
            },
            {
                "name": "version_label",
                "required": true,
                "prompt": "Version",
                "default_strategy": "git_commit_or_dev"
            }
        ],
        "client_filled": {
            "owner.pub_id": "HUBU_REGISTRATION_OWNER_ID from setup or user_id from GET /registration/owner",
            "agent_identity.vendor": "codex",
            "agent_name.default_template": "{vendor}-{workspace}",
            "harness": "configured launch target",
            "role": "configured role",
            "model.provider": "reported model provider when known",
            "model.model": "reported model when known",
            "runtime.environment": "development",
            "hubu_client.name": "current_client_name",
            "hubu_client.version": "current_client_version"
        },
        "role_registration": {
            "agent_kind": "harness_agent",
            "agent_name": "{harness}/{role}",
            "role_and_harness_format": "1 to 64 lowercase ASCII letters, digits, hyphens or underscores, beginning with a letter",
            "stable_fields": ["protocol_version", "owner", "agent_kind", "agent_name", "harness", "role"],
            "versioned_reports": ["hubu_client", "model"],
            "hash_rule": "Hash each complete payload. Report hubu_client and model in the version payload.",
            "runtime.provider": "configured harness, including tunnel regardless of the connecting client",
            "legacy": "For Codex with no explicit role, retain the v0.3.0 identity payload and default name. agent_identity.vendor is the compatibility default for earlier clients only."
        },
        "identity_payload": {
            "required": [
                "protocol_version",
                "owner",
                "agent_name",
                "agent_kind"
            ],
            "optional": [
                "source_repository_url",
                "package_ref",
                "issuer",
                "agent_public_key_id"
            ]
        },
        "version_payload": {
            "required": [
                "protocol_version",
                "identity_fingerprint",
                "version_label",
                "runtime",
                "hubu_client"
            ],
            "optional": [
                "code",
                "model",
                "tool_manifest_digest",
                "permission_manifest_digest",
                "config_digest"
            ]
        },
        "review_fields": [
            "agent_name",
            "owner",
            "agent_kind",
            "version_label",
            "harness", "role", "hubu_client", "model",
            "runtime.provider",
            "runtime.environment",
            "code.repository_url"
        ],
        "identity_resolution": {
            "stable_agent_id": "agt_ IDs never change; budgets, holds, policy assignments, accounts, and ledger rows stay keyed by them",
            "idempotent_registration": "matching identity and version content reuses the existing agt_, agv_, and aga_ records; identity_resolution is created, reused, or alias",
            "conflicts": "an existing identity fingerprint with a different owner or agent type, or an existing version fingerprint with different version content, is rejected",
            "after_rename": {
                "current_name": "resolves through the fingerprint alias table to the same agent; identical version payloads reuse the same agv_ and aga_ records; no warning",
                "previous_name": "resolves to the same agent and returns a `stale_agent_identity` warning; no identity, name change, or revision is created",
                "response_fields": ["identity_resolution", "warnings"]
            },
            "client_action_on_warning": "show the warning to the human and update the configured agent_name to warnings[].current_display_name",
            "name_normalization": "trimmed, case-insensitive",
            "unique_names": "agent names are unique per owner after normalization; registering a new identity under an existing agent's name fails with HTTP 409 display_name_conflict and details.existing_agent_id",
            "reserved_names": "a previous name stays reserved for its agent; another agent of the same owner cannot register or be renamed into it",
            "protocol_unchanged": "canonicalization, hashing, and server-side fingerprint recompute-and-reject are identical to protocol v1"
        },
        "agent_credential": {
            "summary": "each agent has its own credential bound to one account; Hubu stores only a verification hash and never sees the secret",
            "format": "hubu_agent_<credential_id>_<secret>: credential_id is 16 random bytes and secret 32 random bytes, both lowercase base32 without padding",
            "verification_hash": "sha256: followed by the lowercase hex SHA-256 of the secret part",
            "minted_by": "the client that registers (the Hubu MCP server); it writes the credential to the agent's own credential file with mode 0600 before registering",
            "register_field": "send agent_credential {credential_id, verification_hash, harness?} beside the envelope or simple fields in POST /agents/register",
            "registration_credential": "hubu_reg_<credential_id>_<secret>, written by hubu init <harness>; it can read user_id and display_name from GET /registration/owner and submit POST /agents/register with agent_credential",
            "pending": "a new credential is pending until the owner confirms it with POST /agents/confirm (an owner action); every request with it is refused with agent_pending_owner_confirmation",
            "pending_limits": "at most 10 registrations wait for the owner at once (too_many_pending_agents); an unconfirmed registration expires after 7 days",
            "re_registration": "the same identity with the same credential returns the existing ids; a different credential while one is pending or active is refused with agent_already_registered",
            "revoke": "POST /agents/credential/revoke (owner action): the credential is refused on its next request with agent_credential_revoked; budget, ledger and ids stay",
            "rotate": "POST /agents/credential/rotate {agent_id, credential_id, verification_hash} (owner action): activates the new hash and revokes the old one",
            "spend_binding": "POST /spend/authorize, /spend and /spend/void take the account from the agent credential. A different account_id is refused with agent_account_mismatch",
            "sessions": "Open with the active agent credential at POST /agents/sessions. Send the returned session_id in Hubu-Session on spend calls. End the connection with POST /agents/sessions/end and the same header. Sessions expire after 24 hours idle",
            "credential_status": "GET /agents and the registration response report credential_status: pending, active, revoked or expired"
        },
        "rename": {
            "actor": "human_owner_only",
            "endpoint": "POST /agents/rename",
            "body": ["agent_id", "name", "reason"],
            "owner_presence": OWNER_PRESENCE_GUIDANCE,
            "history_endpoint": "GET /agents/history?agent_id=agt_...",
            "cli": ["hubu agent rename --agent-id agt_... --name NEW_NAME --reason TEXT", "hubu agent history --agent-id agt_..."],
            "agents_must_not": "agents and agent sessions must not rename themselves; rename is not exposed through hubu-unified-mcp",
            "immutable": ["owner", "agent_kind", "version payloads (agv_)"],
            "collisions": "a rename whose fingerprint or normalized name belongs to another agent is rejected; agents are never merged"
        }
    })
}

fn init(body: String, state: &ServerState) -> Result<InitHttpResponse> {
    let request: InitHttpRequest = if body.trim().is_empty() {
        InitHttpRequest {
            username: None,
            display_name: None,
            email: None,
        }
    } else {
        serde_json::from_str(&body)?
    };

    let user = state
        .users
        .lock()
        .map_err(|_| anyhow!("user manager lock poisoned"))?
        .create_user(CreateUserRequest {
            username: request.username,
            display_name: request
                .display_name
                .unwrap_or_else(|| "Hubu User".to_string()),
            email: request.email,
        })?;
    state.auth.select_owner_user(&user.id)?;

    Ok(InitHttpResponse {
        user_id: user.pub_id,
        username: user.username,
        display_name: user.display_name,
    })
}

fn current_user(state: &ServerState) -> Result<CurrentUserHttpResponse> {
    let user = authenticated_user(state)?;
    Ok(CurrentUserHttpResponse {
        user_id: user.pub_id,
        username: user.username,
        display_name: user.display_name,
        email: user.email,
    })
}

fn list_users(state: &ServerState) -> Result<UserListHttpResponse> {
    let current_user_id = state.auth.owner_user_id()?;
    let users = state
        .users
        .lock()
        .map_err(|_| anyhow!("user manager lock poisoned"))?
        .list_users()?
        .into_iter()
        .map(|user| user_http_response(user, &current_user_id))
        .collect();
    Ok(UserListHttpResponse { users })
}

fn user_http_response(user: User, current_user_id: &UserId) -> UserHttpResponse {
    let current = user.id == *current_user_id;
    UserHttpResponse {
        user_id: user.pub_id,
        username: user.username,
        display_name: user.display_name,
        email: user.email,
        status: match user.status {
            hubu_common::models::UserStatus::Active => "active".to_string(),
            hubu_common::models::UserStatus::Suspended => "suspended".to_string(),
        },
        current,
        created_at: user.created_at.to_rfc3339(),
    }
}

fn register_agent(body: String, state: &ServerState) -> Result<RegisterAgentHttpResponse> {
    register_agent_as(body, state, &agent_credentials::Principal::owner())
}

/// Registers for the presenting principal. A registration that brings
/// `agent_credential` records it as pending for the owner to confirm; a
/// registration credential must bring one (HUB-357).
fn register_agent_as(
    body: String,
    state: &ServerState,
    principal: &agent_credentials::Principal,
) -> Result<RegisterAgentHttpResponse> {
    let mut submitted = agent_credentials::submitted_credential(&body)?;
    let request: RegisterAgentHttpRequest = serde_json::from_str(&body)?;
    let user = authenticated_user(state)?;
    let bootstrap_harness = principal.registration.as_ref().map(|c| c.harness.as_str());
    let reported_harness = submitted.as_ref().and_then(|c| c.harness.as_deref());
    let credential_harness = bootstrap_harness
        .or_else(|| principal.agent.as_ref().and_then(|c| c.harness.as_deref()))
        .or(reported_harness);
    let (request_shape, envelope) = match request {
        RegisterAgentHttpRequest::Envelope(envelope) => ("envelope", envelope),
        RegisterAgentHttpRequest::Simple(request) => {
            // The short form predates named roles. A non-Codex bootstrap
            // carries its launch target; clients with named Codex roles submit
            // a full envelope to distinguish them from v0.3.0 agents.
            let target = credential_harness.filter(|h| *h != "codex");
            (
                "simple",
                registration_envelope(&request.name, &request.version, &user.pub_id, target),
            )
        }
    };
    let harness = envelope.identity.payload["harness"]
        .as_str()
        .unwrap_or("codex");
    if credential_harness.is_some_and(|h| h != harness)
        || reported_harness.is_some_and(|h| h != harness)
    {
        return Err(anyhow!(
            "registration harness does not match the credential's harness"
        ));
    }
    if let Some(credential) = &mut submitted {
        credential.harness = Some(harness.into());
    }
    log_event(
        "info",
        "agent_registration_received",
        json!({
            "request_shape": request_shape,
            "protocol_version": envelope.protocol_version,
        }),
    );
    let registration_request = registration_request_from_envelope(envelope, &user)?;
    let submitted_fingerprint = registration_request.identity_fingerprint.clone();

    // One lock for resolve + register so a concurrent rename cannot slip between.
    let response = {
        let mut registration = state
            .registration
            .lock()
            .map_err(|_| anyhow!("registration manager lock poisoned"))?;
        // Registration is idempotent: matching identity and version content
        // reuses the existing records directly or through a rename alias.
        // Owner, agent-type, and version-content
        // conflicts are still rejected by the registration manager.
        let existing = registration.resolve_identity_fingerprint(
            &registration_request.owner_user_id,
            &submitted_fingerprint,
        )?;
        agent_credentials::precheck_registration(
            principal,
            submitted.as_ref(),
            existing.as_ref().map(|resolution| &resolution.agent.id),
            &registration_request.owner_user_id,
            state,
        )?;
        let response = registration.register_agent(registration_request)?;
        let identity_resolution = match existing {
            None => "created",
            Some(_) if response.resolved_via_alias => "alias",
            Some(_) => "reused",
        };
        (response, identity_resolution)
    };
    let (response, identity_resolution) = response;
    let credential_status = agent_credentials::record_registration(
        principal,
        submitted,
        &response.agent,
        &response.account,
        state,
    )?;
    let warnings =
        if response.resolved_via_alias && response.agent.fingerprint != submitted_fingerprint {
            let warning = agent_identity::stale_identity_warning(
                &response.agent.pub_id,
                &submitted_fingerprint,
                &response.agent.fingerprint,
                &response.agent.display_name,
            );
            log_event(
                "warn",
                "agent_registration_previous_name",
                json!({
                    "user_id": user.id.to_string(),
                    "agent_pub_id": response.agent.pub_id,
                    "submitted_identity_fingerprint": submitted_fingerprint,
                    "current_identity_fingerprint": response.agent.fingerprint,
                }),
            );
            vec![warning]
        } else {
            Vec::new()
        };

    log_event(
        "info",
        "agent_registration_completed",
        json!({
            "user_id": user.id.to_string(),
            "user_pub_id": user.pub_id,
            "agent_id": response.agent.id.to_string(),
            "agent_pub_id": response.agent.pub_id,
            "version_id": response.version.id.to_string(),
            "version_pub_id": response.version.pub_id,
            "account_id": response.account.id.to_string(),
            "account_pub_id": response.account.pub_id,
        }),
    );
    Ok(RegisterAgentHttpResponse {
        user_id: user.pub_id,
        agent_id: response.agent.pub_id.clone(),
        agent_pub_id: response.agent.pub_id,
        version_id: response.version.pub_id,
        account_id: response.account.pub_id,
        identity_resolution,
        credential_status,
        warnings,
    })
}

#[cfg(test)]
fn simple_registration_envelope(
    agent_name: &str,
    version_label: &str,
    owner_pub_id: &str,
) -> RegistrationEnvelope {
    registration_envelope(agent_name, version_label, owner_pub_id, None)
}

fn registration_envelope(
    agent_name: &str,
    version_label: &str,
    owner_pub_id: &str,
    role_harness: Option<&str>,
) -> RegistrationEnvelope {
    let identity_payload = hubu_core::registration::identity_payload(
        REGISTRATION_PROTOCOL_VERSION,
        owner_pub_id,
        agent_name,
        role_harness,
    );
    let display_name = identity_payload["agent_name"]
        .as_str()
        .expect("generated name")
        .to_owned();
    let identity_fingerprint = fingerprint_payload(&identity_payload);
    let version_payload = json!({
        "protocol_version": REGISTRATION_PROTOCOL_VERSION,
        "identity_fingerprint": identity_fingerprint,
        "version_label": version_label,
        "runtime": {
            "provider": role_harness.unwrap_or("codex"),
            "environment": "development"
        },
        "hubu_client": {
            "name": role_harness.unwrap_or("hubu-cli"),
            "version": if role_harness.is_some() {"unknown"} else {env!("CARGO_PKG_VERSION")}
        }
    });
    let version_fingerprint = fingerprint_payload(&version_payload);

    RegistrationEnvelope {
        protocol_version: REGISTRATION_PROTOCOL_VERSION.to_string(),
        identity: RegistrationPayloadWithFingerprint {
            payload: identity_payload,
            fingerprint: identity_fingerprint,
        },
        version: RegistrationPayloadWithFingerprint {
            payload: version_payload,
            fingerprint: version_fingerprint,
        },
        review: Some(RegistrationReview {
            display_name: Some(display_name),
            description: Some("Registered through the Hubu CLI".to_string()),
        }),
        signature: None,
    }
}

fn registration_request_from_envelope(
    envelope: RegistrationEnvelope,
    user: &User,
) -> Result<RegisterAgentRequest> {
    if envelope.protocol_version != REGISTRATION_PROTOCOL_VERSION {
        return Err(anyhow!(
            "unsupported registration protocol version `{}`",
            envelope.protocol_version
        ));
    }
    if envelope.signature.is_some() {
        return Err(anyhow!("registration signatures are not supported yet"));
    }

    verify_payload_fingerprint("identity", &envelope.identity)?;
    verify_payload_fingerprint("version", &envelope.version)?;
    validate_required_registration_payloads(&envelope)?;

    let identity_fingerprint = envelope.identity.fingerprint;
    let version_fingerprint = envelope.version.fingerprint;
    if string_field(&envelope.version.payload, "identity_fingerprint")? != identity_fingerprint {
        return Err(anyhow!(
            "version payload identity_fingerprint does not match identity fingerprint"
        ));
    }

    let owner = envelope
        .identity
        .payload
        .get("owner")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("identity payload missing owner object"))?;
    if owner.get("type").and_then(Value::as_str) != Some("hubu_user") {
        return Err(anyhow!("identity payload owner.type must be `hubu_user`"));
    }
    let owner_pub_id = owner
        .get("pub_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("identity payload owner.pub_id must be a string"))?;
    if owner_pub_id != user.pub_id {
        return Err(anyhow!(
            "identity payload owner.pub_id must match the current Hubu user"
        ));
    }
    log_event(
        "info",
        "agent_registration_fingerprints_verified",
        json!({
            "user_id": user.id.to_string(),
            "user_pub_id": user.pub_id,
            "identity_fingerprint": identity_fingerprint,
            "version_fingerprint": version_fingerprint,
        }),
    );

    let agent_name = string_field(&envelope.identity.payload, "agent_name")?;
    let agent_kind = string_field(&envelope.identity.payload, "agent_kind")?;
    let agent_type = match agent_kind.as_str() {
        "codex_agent"
            if envelope.identity.payload.get("harness").is_none()
                && envelope.identity.payload.get("role").is_none() =>
        {
            AgentType::AutonomousAgent
        }
        "harness_agent" => {
            let identity = &envelope.identity.payload;
            let harness = string_field(identity, "harness")?;
            let role = string_field(identity, "role")?;
            if !hubu_core::registration::valid_registration_slug(&harness)
                || !hubu_core::registration::valid_registration_slug(&role)
                || agent_name != hubu_core::registration::role_display_name(&harness, &role)
            {
                return Err(anyhow!("role registrations require harness and role slugs and the qualified agent_name harness/role"));
            }
            if identity.as_object().is_some_and(|fields| {
                fields.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "protocol_version"
                            | "owner"
                            | "agent_kind"
                            | "agent_name"
                            | "harness"
                            | "role"
                    )
                })
            }) {
                return Err(anyhow!("unknown role identity field"));
            }
            if identity["owner"]
                .as_object()
                .is_some_and(|owner| owner.len() != 2)
            {
                return Err(anyhow!("role identity owner accepts only type and pub_id"));
            }
            let version = &envelope.version.payload;
            if version.get("model").is_some() && model_identity_from_payload(version).is_none() {
                return Err(anyhow!("reported model requires provider and model"));
            }
            if version["runtime"]["provider"] != harness {
                return Err(anyhow!(
                    "version runtime.provider must be the configured harness"
                ));
            }
            AgentType::AutonomousAgent
        }
        other => return Err(anyhow!("unsupported agent_kind `{other}`")),
    };
    let version_label = string_field(&envelope.version.payload, "version_label")?;

    let identity_payload = envelope.identity.payload.clone();
    let review = envelope.review;
    let display_name = review
        .as_ref()
        .and_then(|review| review.display_name.clone())
        .unwrap_or_else(|| agent_name.clone());
    if agent_kind == "harness_agent" && display_name != agent_name {
        return Err(anyhow!(
            "role registration display_name must match its qualified agent_name"
        ));
    }
    let description = review
        .and_then(|review| review.description)
        .or_else(|| Some("Registered through the Hubu registration protocol".to_string()));

    Ok(RegisterAgentRequest {
        display_name,
        description,
        owner_user_id: user.id.clone(),
        agent_type,
        identity_fingerprint,
        version_fingerprint,
        code_ref: code_reference_from_payload(&envelope.version.payload),
        model: model_identity_from_payload(&envelope.version.payload),
        runtime: runtime_identity_from_payload(&envelope.version.payload)?,
        mcp_client_name: nested_string_field(&envelope.version.payload, "hubu_client", "name"),
        mcp_client_version: nested_string_field(
            &envelope.version.payload,
            "hubu_client",
            "version",
        )
        .or(Some(version_label)),
        identity_payload: Some(identity_payload),
    })
}

fn validate_required_registration_payloads(envelope: &RegistrationEnvelope) -> Result<()> {
    require_payload_protocol_version("identity", &envelope.identity.payload)?;
    require_payload_protocol_version("version", &envelope.version.payload)?;
    require_object_field("identity", &envelope.identity.payload, "owner")?;
    string_field(&envelope.identity.payload, "agent_name")?;
    string_field(&envelope.identity.payload, "agent_kind")?;
    string_field(&envelope.version.payload, "identity_fingerprint")?;
    string_field(&envelope.version.payload, "version_label")?;
    let runtime = require_object_field("version", &envelope.version.payload, "runtime")?;
    require_nested_string_field("version", runtime, "runtime", "provider")?;
    require_nested_string_field("version", runtime, "runtime", "environment")?;
    let hubu_client = require_object_field("version", &envelope.version.payload, "hubu_client")?;
    require_nested_string_field("version", hubu_client, "hubu_client", "name")?;
    require_nested_string_field("version", hubu_client, "hubu_client", "version")?;
    Ok(())
}

fn require_payload_protocol_version(label: &str, payload: &Value) -> Result<()> {
    let protocol_version = string_field(payload, "protocol_version")?;
    if protocol_version != REGISTRATION_PROTOCOL_VERSION {
        return Err(anyhow!(
            "{label} payload protocol_version must be `{REGISTRATION_PROTOCOL_VERSION}`"
        ));
    }
    Ok(())
}

fn require_object_field<'a>(
    label: &str,
    payload: &'a Value,
    field: &str,
) -> Result<&'a serde_json::Map<String, Value>> {
    payload
        .get(field)
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("{label} payload missing object field `{field}`"))
}

fn require_nested_string_field(
    label: &str,
    object: &serde_json::Map<String, Value>,
    object_name: &str,
    field: &str,
) -> Result<String> {
    object
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{label} payload missing string field `{object_name}.{field}`"))
}

fn verify_payload_fingerprint(
    label: &str,
    payload: &RegistrationPayloadWithFingerprint,
) -> Result<()> {
    let expected = fingerprint_payload(&payload.payload);
    if payload.fingerprint != expected {
        return Err(anyhow!(
            "{label} fingerprint mismatch: expected {expected}, got {}",
            payload.fingerprint
        ));
    }
    Ok(())
}

fn string_field(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("payload missing string field `{field}`"))
}

fn nested_string_field(payload: &Value, object: &str, field: &str) -> Option<String> {
    payload
        .get(object)
        .and_then(Value::as_object)
        .and_then(|object| object.get(field))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn code_reference_from_payload(payload: &Value) -> Option<CodeReference> {
    let code = payload.get("code")?.as_object()?;
    Some(CodeReference {
        repository_url: code
            .get("repository_url")
            .and_then(Value::as_str)
            .map(str::to_string),
        commit_sha: code
            .get("commit_sha")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn model_identity_from_payload(payload: &Value) -> Option<ModelIdentity> {
    let model = payload.get("model")?.as_object()?;
    Some(ModelIdentity {
        provider: model.get("provider")?.as_str()?.to_string(),
        model: model.get("model")?.as_str()?.to_string(),
        version: model
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn runtime_identity_from_payload(payload: &Value) -> Result<Option<RuntimeIdentity>> {
    let Some(runtime) = payload.get("runtime").and_then(Value::as_object) else {
        return Ok(None);
    };
    let runtime_provider = runtime
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("version payload runtime.provider must be a string"))?
        .to_string();
    let environment = match runtime
        .get("environment")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("version payload runtime.environment must be a string"))?
    {
        "production" => RuntimeEnvironment::Production,
        "staging" => RuntimeEnvironment::Staging,
        "development" => RuntimeEnvironment::Development,
        other => return Err(anyhow!("unsupported runtime.environment `{other}`")),
    };

    Ok(Some(RuntimeIdentity {
        runtime_provider,
        environment,
    }))
}

fn fingerprint_payload(payload: &Value) -> String {
    let canonical = canonical_json(payload);
    let digest = Sha256::digest(canonical.as_bytes());
    format!("{FINGERPRINT_PREFIX}{}", hex_encode(&digest))
}

fn canonical_json(value: &Value) -> String {
    serde_json::to_string(&canonical_value(value)).expect("canonical JSON should serialize")
}

fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        Value::Object(object) => {
            let sorted = object
                .iter()
                .map(|(key, value)| (key.clone(), canonical_value(value)))
                .collect::<BTreeMap<_, _>>();
            Value::Object(sorted.into_iter().collect())
        }
        _ => value.clone(),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("writing to string should not fail");
    }
    encoded
}

/// The requested spend amount is the exact
/// decimal `amount`. It must be positive.
/// The wallet moves whole US-dollar cents. Refuse a wallet spend it can never
/// pay before any decision or budget hold exists, so nothing is left to release
/// (or to race with an executor claim).
fn refuse_unpayable_wallet_spend(request: &SpendHttpRequest) -> Result<()> {
    let currency = match request.currency.as_deref() {
        Some(currency) => currency
            .trim()
            .to_ascii_lowercase()
            .parse::<Currency>()
            .map_err(|error| anyhow!(error))?,
        None => Currency::Usd,
    };
    if currency != Currency::Usd {
        return Err(
            hubu_core::app::SpendApprovalError::UnsupportedPaymentCurrency(currency).into(),
        );
    }
    let amount = requested_spend_amount(request.amount.as_deref())?;
    if amount.legacy_cents_floor() != amount.legacy_cents_ceil() {
        return Err(hubu_core::app::SpendApprovalError::SubCentPaymentRail(amount).into());
    }
    Ok(())
}

fn requested_spend_amount(amount: Option<&str>) -> Result<Amount> {
    decimal_amount(amount, "amount", "spend")
}

/// Parse a positive decimal string at accounting scale.
fn decimal_amount(decimal: Option<&str>, field: &str, subject: &str) -> Result<Amount> {
    let requested = decimal
        .ok_or_else(|| anyhow!("{subject} requires `{field}`"))?
        .parse::<Amount>()?;
    if requested <= Amount::ZERO {
        return Err(anyhow!("{subject} amount must be positive"));
    }
    Ok(requested)
}

fn resolve_policy_scope(
    agent_pub_id: Option<&str>,
    user: &UserContext,
    state: &ServerState,
) -> Result<PolicyAssignmentScope> {
    match agent_pub_id {
        Some(id) => {
            resolve_agent_id_for_user(id, user, state).map(PolicyAssignmentScope::AgentOverride)
        }
        None => Ok(PolicyAssignmentScope::UserDefault),
    }
}

#[cfg(test)]
fn add_policy(body: String, state: &ServerState) -> Result<AddPolicyHttpResponse> {
    apply_policy_request(body, state, None)
}

fn apply_policy_request(
    body: String,
    state: &ServerState,
    delegated_policy_id: Option<&str>,
) -> Result<AddPolicyHttpResponse> {
    let request: AddPolicyHttpRequest = serde_json::from_str(&body)?;

    let user = authenticated_user_context(state)?;
    let actor = authenticated_user(state)?.pub_id;
    let agent_pub_id = request.agent_id;
    let scope = resolve_policy_scope(agent_pub_id.as_deref(), &user, state)?;
    let policy = if let Some(policy_yaml) = request.policy_yaml {
        let mut policy = Policy::from_yaml_str(&policy_yaml)
            .map_err(|error| anyhow!("{}", policy_load_error_message(error)))?;
        policy.owner_user_id = user.user_id.clone();
        validate_policy(&policy)?;
        policy
    } else {
        let amount = decimal_amount(request.daily_limit.as_deref(), "daily_limit", "policy add")?;
        let (limit_value, limit_description) =
            (PolicyValue::Money(amount), format!("USD {amount}"));

        Policy {
            id: match agent_pub_id.as_deref() {
                Some(agent_pub_id) => format!("starter_policy_{agent_pub_id}"),
                None => "starter_policy_default".to_string(),
            },
            version: "starter-1".to_string(),
            owner_user_id: user.user_id.clone(),
            default_effect: Effect::NeedsApproval,
            rules: vec![
                Rule {
                    id: "deny_blocked_merchant".to_string(),
                    effect: Effect::Deny,
                    when: Condition::Eq {
                        field: Field::Merchant,
                        value: PolicyValue::String("blocked-merchant".to_string()),
                    },
                    reason: "merchant is blocked by the starter policy".to_string(),
                },
                Rule {
                    id: "allow_within_starter_limit".to_string(),
                    effect: Effect::Allow,
                    when: Condition::Lte {
                        field: Field::Amount,
                        value: limit_value,
                    },
                    reason: format!(
                        "amount is within the configured single-spend limit of {limit_description}"
                    ),
                },
            ],
        }
    };

    let declarative_key = request.declarative_key.unwrap_or_else(|| policy.id.clone());
    let display_name = request
        .display_name
        .unwrap_or_else(|| declarative_key.clone());
    let policy_version = policy.version.clone();
    let default_decision = effect_name(policy.default_effect).to_string();
    let warnings = policy.amount_warnings();
    let (result, resource_assignments) = {
        let mut governance = state
            .governance
            .lock()
            .map_err(|_| anyhow!("governance store lock poisoned"))?;
        let result = governance.apply_policy_with_assignment_check(
            &user.user_id,
            &declarative_key,
            &display_name,
            &scope,
            &policy,
            request.expected_revision,
            request.expected_hash.as_deref(),
            delegated_policy_id,
            &actor,
            request.source.as_deref().unwrap_or("api"),
        )?;
        let resource_assignments = governance
            .load_policy_assignments()?
            .into_iter()
            .filter(|assignment| {
                assignment.owner_user_id == user.user_id
                    && assignment.policy_id == result.resource.policy_id
            })
            .collect::<Vec<_>>();
        (result, resource_assignments)
    };

    let policy_id = result.resource.policy_id.clone();

    let mut policies = state
        .policies
        .lock()
        .map_err(|_| anyhow!("policy store lock poisoned"))?;
    for assignment in resource_assignments {
        policies.insert(
            (assignment.owner_user_id.clone(), assignment.scope.clone()),
            assignment.into(),
        );
    }
    drop(policies);

    log_event(
        "info",
        "policy_added",
        json!({
            "scope": scope.scope_type(),
            "agent_pub_id": agent_pub_id,
            "policy_id": policy_id,
            "policy_version": policy_version,
            "revision": result.resource.current_revision,
            "payload_hash": result.resource.current_hash,
            "changed": result.changed,
            "default_decision": default_decision,
        }),
    );
    Ok(AddPolicyHttpResponse {
        scope: scope.scope_type().to_string(),
        agent_id: agent_pub_id,
        policy_id,
        declarative_key: result.resource.declarative_key,
        display_name: result.resource.display_name,
        revision: result.resource.current_revision,
        payload_hash: result.resource.current_hash,
        policy_version,
        default_decision,
        changed: result.changed,
        assignment_changed: result.assignment_changed,
        warnings,
    })
}

/// The owner's policy assignments a read may return. For one agent that is
/// only the assignment that applies to it: its override, else the default.
fn policy_assignments_in_scope(
    governance: &SqliteGovernanceRepository,
    user: &UserContext,
    scope: &ReadScope,
) -> Result<Vec<hubu_core::persistence::PolicyAssignmentRecord>> {
    let mut assignments: Vec<_> = governance
        .load_policy_assignments()?
        .into_iter()
        .filter(|assignment| assignment.owner_user_id == user.user_id)
        .collect();
    if let ReadScope::Account { agent_id, .. } = scope {
        let own = PolicyAssignmentScope::AgentOverride(agent_id.clone());
        let applies = assignments
            .iter()
            .position(|assignment| assignment.scope == own)
            .or_else(|| {
                assignments
                    .iter()
                    .position(|assignment| assignment.scope == PolicyAssignmentScope::UserDefault)
            });
        assignments = applies
            .map(|index| assignments.swap_remove(index))
            .into_iter()
            .collect();
    }
    Ok(assignments)
}

fn list_policies(state: &ServerState, scope: &ReadScope) -> Result<PolicyListHttpResponse> {
    let user = scope.user_context(state)?;
    let governance = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?;
    let assignments = policy_assignments_in_scope(&governance, &user, scope)?;
    let resources = governance.load_policies(&user.user_id)?;
    drop(governance);

    let mut policies = Vec::new();
    for resource in resources {
        let resource_assignments = assignments
            .iter()
            .filter(|assignment| assignment.policy_id == resource.policy_id)
            .cloned()
            .collect::<Vec<_>>();
        if resource_assignments.is_empty() {
            // An unassigned policy applies to no agent.
            if matches!(scope, ReadScope::Account { .. }) {
                continue;
            }
            policies.push(PolicyHttpResponse {
                scope: "unassigned".to_string(),
                agent_id: None,
                policy_id: resource.policy_id,
                declarative_key: resource.declarative_key,
                display_name: resource.display_name,
                revision: resource.current_revision,
                payload_hash: resource.current_hash,
                policy_version: resource.policy.version,
                default_decision: effect_name(resource.policy.default_effect).to_string(),
                rules: resource.policy.rules.len(),
                attached_at: resource.created_at.to_rfc3339(),
                updated_at: resource.updated_at.to_rfc3339(),
            });
        } else {
            policies.extend(
                resource_assignments
                    .into_iter()
                    .map(|assignment| policy_http_response(assignment, state))
                    .collect::<Result<Vec<_>>>()?,
            );
        }
    }

    Ok(PolicyListHttpResponse { policies })
}

fn policy_http_response(
    assignment: hubu_core::persistence::PolicyAssignmentRecord,
    state: &ServerState,
) -> Result<PolicyHttpResponse> {
    let resource = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?
        .load_policy(&assignment.owner_user_id, &assignment.policy_id)?
        .ok_or_else(|| anyhow!("policy resource {} is missing", assignment.policy_id))?;
    let agent_id = match &assignment.scope {
        PolicyAssignmentScope::UserDefault => None,
        PolicyAssignmentScope::AgentOverride(agent_id) => {
            Some(registration_agent_pub_id(agent_id, state)?)
        }
    };
    Ok(PolicyHttpResponse {
        scope: assignment.scope.scope_type().to_string(),
        agent_id,
        policy_id: assignment.policy_id,
        declarative_key: resource.declarative_key,
        display_name: resource.display_name,
        revision: resource.current_revision,
        payload_hash: resource.current_hash,
        policy_version: assignment.policy.version,
        default_decision: effect_name(assignment.policy.default_effect).to_string(),
        rules: assignment.policy.rules.len(),
        attached_at: assignment.created_at.to_rfc3339(),
        updated_at: assignment.updated_at.to_rfc3339(),
    })
}

/// The policy a request selects. An agent's own credential selects the policy
/// that applies to it whether it names its own agent or nothing.
fn policy_selector(
    request: &HttpRequest,
    state: &ServerState,
    scope: &ReadScope,
) -> Result<(UserContext, String)> {
    let user = scope.user_context(state)?;
    if let Some(selector) = request.query.get("policy_id") {
        return Ok((user, selector.clone()));
    }
    let wanted = match request.query.get("agent_id") {
        Some(id) => PolicyAssignmentScope::AgentOverride(scope.resolve_agent(id, &user, state)?),
        None => PolicyAssignmentScope::UserDefault,
    };
    let governance = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?;
    let assignment = policy_assignments_in_scope(&governance, &user, scope)?
        .into_iter()
        .find(|assignment| matches!(scope, ReadScope::Account { .. }) || assignment.scope == wanted)
        .ok_or_else(|| anyhow!("no policy assignment found for requested scope"))?;
    Ok((user, assignment.policy_id))
}

fn inspect_policy(
    request: &HttpRequest,
    state: &ServerState,
    scope: &ReadScope,
    export: bool,
) -> Result<Value> {
    let (user, selector) = policy_selector(request, state, scope)?;
    let governance = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?;
    let assignments = policy_assignments_in_scope(&governance, &user, scope)?;
    let resource = governance
        .load_policy(&user.user_id, &selector)?
        .filter(|resource| {
            matches!(scope, ReadScope::Owner)
                || assignments
                    .iter()
                    .any(|assignment| assignment.policy_id == resource.policy_id)
        })
        .ok_or_else(|| anyhow!("unknown policy `{selector}`"))?;
    let assignments = assignments
        .into_iter()
        .filter(|assignment| assignment.policy_id == resource.policy_id)
        .map(|assignment| {
            let agent_id = match assignment.scope {
                PolicyAssignmentScope::UserDefault => None,
                PolicyAssignmentScope::AgentOverride(ref agent_id) => {
                    Some(registration_agent_pub_id(agent_id, state)?)
                }
            };
            Ok(json!({
                "scope": assignment.scope.scope_type(),
                "agent_id": agent_id,
                "attached_at": assignment.created_at.to_rfc3339(),
                "updated_at": assignment.updated_at.to_rfc3339(),
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let policy_value = serde_json::to_value(&resource.policy)?;
    let mut response = json!({
        "policy_id": resource.policy_id,
        "declarative_key": resource.declarative_key,
        "display_name": resource.display_name,
        "revision": resource.current_revision,
        "payload_hash": resource.current_hash,
        "created_at": resource.created_at.to_rfc3339(),
        "updated_at": resource.updated_at.to_rfc3339(),
        "policy": policy_value,
        "assignments": assignments,
    });
    if export {
        response["policy_yaml"] = Value::String(resource.policy.to_yaml_string()?);
    }
    Ok(response)
}

fn policy_history(request: &HttpRequest, state: &ServerState, scope: &ReadScope) -> Result<Value> {
    let (user, selector) = policy_selector(request, state, scope)?;
    let governance = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?;
    let revisions = governance.load_policy_history(&user.user_id, &selector)?;
    if revisions.is_empty() {
        return Err(anyhow!("unknown policy `{selector}`"));
    }
    let audit = governance.load_policy_audit(&user.user_id, &selector)?;
    Ok(json!({ "policy_id": revisions[0].policy_id, "revisions": revisions, "audit": audit }))
}

fn policy_diff(request: &HttpRequest, state: &ServerState, scope: &ReadScope) -> Result<Value> {
    let (user, selector) = policy_selector(request, state, scope)?;
    let from_revision = request
        .query
        .get("from_revision")
        .ok_or_else(|| anyhow!("policy diff requires `from_revision`"))?
        .parse::<u64>()
        .context("invalid from_revision")?;
    let governance = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?;
    let resource = governance
        .load_policy(&user.user_id, &selector)?
        .ok_or_else(|| anyhow!("unknown policy `{selector}`"))?;
    let to_revision = request
        .query
        .get("to_revision")
        .map(|value| value.parse::<u64>().context("invalid to_revision"))
        .transpose()?
        .unwrap_or(resource.current_revision);
    let from = governance
        .load_policy_revision(&user.user_id, &selector, from_revision)?
        .ok_or_else(|| anyhow!("unknown policy revision {from_revision}"))?;
    let to = governance
        .load_policy_revision(&user.user_id, &selector, to_revision)?
        .ok_or_else(|| anyhow!("unknown policy revision {to_revision}"))?;
    let from_value = serde_json::to_value(&from.policy)?;
    let to_value = serde_json::to_value(&to.policy)?;
    let mut changed_paths = Vec::new();
    collect_changed_paths("", &from_value, &to_value, &mut changed_paths);
    Ok(json!({
        "policy_id": resource.policy_id,
        "from_revision": from_revision,
        "to_revision": to_revision,
        "from_hash": from.payload_hash,
        "to_hash": to.payload_hash,
        "changed_paths": changed_paths,
        "from": from_value,
        "to": to_value,
    }))
}

fn collect_changed_paths(prefix: &str, from: &Value, to: &Value, paths: &mut Vec<String>) {
    match (from, to) {
        (Value::Object(from), Value::Object(to)) => {
            let keys = from
                .keys()
                .chain(to.keys())
                .collect::<std::collections::BTreeSet<_>>();
            for key in keys {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                match (from.get(key), to.get(key)) {
                    (Some(from), Some(to)) => collect_changed_paths(&path, from, to, paths),
                    _ => paths.push(path),
                }
            }
        }
        _ if from != to => paths.push(prefix.to_string()),
        _ => {}
    }
}

fn policy_load_error_message(error: PolicyLoadError) -> String {
    match error {
        PolicyLoadError::ReadFile { path, source } => {
            format!("failed to read policy file `{path}`: {source}")
        }
        PolicyLoadError::ParseYaml { source } => {
            format!("failed to parse policy yaml: {source}")
        }
        PolicyLoadError::SerializeYaml { source } => {
            format!("failed to serialize policy yaml: {source}")
        }
        PolicyLoadError::Validation { source } => {
            format!("invalid policy: {source}")
        }
    }
}

/// `GET /agents`: the owner's agents, or every owner's with `include_all`.
/// An agent's own credential sees only its own record either way.
fn list_agents_for_scope(
    state: &ServerState,
    scope: &ReadScope,
    include_all: bool,
) -> Result<AgentListHttpResponse> {
    let user = scope.user_context(state)?;
    let mut agents = if include_all && matches!(scope, ReadScope::Owner) {
        list_all_agents(state)?
    } else {
        let owner = owner_metadata_for_user_id(&user.user_id, state)?;
        state
            .registration
            .lock()
            .map_err(|_| anyhow!("registration manager lock poisoned"))?
            .agents_for_user(&user.user_id)?
            .into_iter()
            .map(|agent| (agent.agent.id.clone(), agent_http_response(agent, &owner)))
            .collect()
    };
    agents.retain(|(agent_id, _)| scope.admits_agent(agent_id));
    Ok(AgentListHttpResponse {
        agents: with_credential_statuses(agents, state)?,
    })
}

fn list_all_agents(state: &ServerState) -> Result<Vec<(AgentId, AgentHttpResponse)>> {
    let users = state
        .users
        .lock()
        .map_err(|_| anyhow!("user manager lock poisoned"))?
        .list_users()?;
    let registration = state
        .registration
        .lock()
        .map_err(|_| anyhow!("registration manager lock poisoned"))?;
    let mut agents = Vec::new();
    for user in users {
        let owner = OwnerHttpMetadata {
            pub_id: user.pub_id,
            username: user.username,
            display_name: user.display_name,
        };
        agents.extend(
            registration
                .agents_for_user(&user.id)?
                .into_iter()
                .map(|agent| (agent.agent.id.clone(), agent_http_response(agent, &owner))),
        );
    }
    Ok(agents)
}

fn agent_http_response(agent: AgentWithAccount, owner: &OwnerHttpMetadata) -> AgentHttpResponse {
    AgentHttpResponse {
        harness: agent.harness.unwrap_or_else(|| "codex".into()),
        role: agent
            .role
            .clone()
            .unwrap_or_else(|| agent.agent.display_name.clone()),
        configured_role: agent.role,
        agent_id: agent.agent.pub_id,
        display_name: agent.agent.display_name,
        description: agent.agent.description,
        owner_user_id: owner.pub_id.clone(),
        owner_username: owner.username.clone(),
        agent_type: match agent.agent.agent_type {
            AgentType::InteractiveAgent => "interactive_agent",
            AgentType::AutonomousAgent => "agent",
        }
        .to_string(),
        status: match agent.agent.agent_status {
            hubu_common::models::identity::AgentStatus::Active => "active",
            hubu_common::models::identity::AgentStatus::Suspended => "suspended",
        }
        .to_string(),
        account_id: agent.account.pub_id,
        account_status: match agent.account.account_status {
            hubu_common::models::account::AccountStatus::Active => "active",
            hubu_common::models::account::AccountStatus::Suspended => "suspended",
        }
        .to_string(),
        credential_status: None,
        created_at: agent.agent.created_at.to_rfc3339(),
    }
}

/// Fills each agent's credential status from the credential store.
fn with_credential_statuses(
    agents: Vec<(AgentId, AgentHttpResponse)>,
    state: &ServerState,
) -> Result<Vec<AgentHttpResponse>> {
    let statuses =
        agent_credentials::credential_statuses(agents.iter().map(|(id, _)| id.clone()), state)?;
    Ok(agents
        .into_iter()
        .map(|(id, mut agent)| {
            agent.credential_status = statuses.get(&id).copied();
            agent
        })
        .collect())
}

#[cfg(test)]
fn create_budget(body: String, state: &ServerState) -> Result<CreateBudgetHttpResponse> {
    create_budget_at(body, state, Utc::now())
}

fn create_budget_at(
    body: String,
    state: &ServerState,
    now: DateTime<Utc>,
) -> Result<CreateBudgetHttpResponse> {
    let request: CreateBudgetHttpRequest = serde_json::from_str(&body)?;
    let amount_limit = decimal_amount(request.amount.as_deref(), "amount", "budget")?;
    let budget_currency = normalize_spend_currency(request.currency.as_deref())?;

    let authenticated_user = authenticated_user(state)?;
    let user = UserContext::new(authenticated_user.id.clone());
    let agent_id = required_budget_agent_id(request.agent_id.as_deref(), &user, state)?;
    let period = TimePeriod::new(
        parse_optional_datetime(request.starting_at)?.unwrap_or(now),
        parse_optional_datetime(request.ending_before)?,
    )
    .map_err(|error| anyhow!("invalid budget period: {error:?}"))?;
    let response = state
        .budgets
        .lock()
        .map_err(|_| anyhow!("budget manager lock poisoned"))?
        .create_single_budget_with_provenance(
            CreateSingleBudgetRequest {
                agent_id: agent_id.clone(),
                amount_limit,
                currency: budget_currency,
                period,
            },
            BudgetVersionProvenance::new(authenticated_user.pub_id, "hubu-api:create-budget"),
        )?;

    log_event(
        "info",
        "budget_created",
        json!({
            "budget_id": response.budget.id.to_string(),
            "user_id": user.user_id.to_string(),
            "agent_id": agent_id.to_string(),
            "amount": response.version.amount_limit.display(),
            "currency": response.budget.currency.to_string(),
            "starting_at": response.budget.period.starting_at.to_rfc3339(),
            "ending_before": response.budget.period.ending_before.map(|value| value.to_rfc3339()),
        }),
    );
    let budget = BudgetWithBalance {
        budget: response.budget,
        version: response.version,
        balance: response.balance,
    };
    let spending_target_warnings = spending_target_warnings_for_periods(
        &user,
        std::slice::from_ref(&budget.budget.period),
        budget.budget.currency,
        state,
    )?;
    Ok(CreateBudgetHttpResponse {
        budget: budget_response_at(budget, state, now)?,
        spending_target_warnings,
    })
}

fn set_spending_target(body: String, state: &ServerState) -> Result<SetSpendingTargetHttpResponse> {
    let request: SetSpendingTargetHttpRequest = serde_json::from_str(&body)?;
    let target_amount = decimal_amount(request.amount.as_deref(), "amount", "spending target")?;

    let user = authenticated_user_context(state)?;
    let period = TimePeriod::new(
        parse_optional_datetime(request.starting_at)?.unwrap_or_else(Utc::now),
        parse_optional_datetime(request.ending_before)?,
    )
    .map_err(|error| anyhow!("invalid spending target period: {error:?}"))?;
    let response = state
        .spending_targets
        .lock()
        .map_err(|_| anyhow!("spending target manager lock poisoned"))?
        .create_target(CreateSpendingTargetRequest {
            owner_user_id: user.user_id.clone(),
            target_amount,
            currency: Currency::Usd,
            period,
        })?;
    state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?
        .save_spending_target(&response)?;

    Ok(SetSpendingTargetHttpResponse {
        target: spending_target_response(response, state)?,
    })
}

fn list_spending_targets(
    state: &ServerState,
    include_all: bool,
) -> Result<ListSpendingTargetsHttpResponse> {
    let user = authenticated_user_context(state)?;
    let targets = {
        let manager = state
            .spending_targets
            .lock()
            .map_err(|_| anyhow!("spending target manager lock poisoned"))?;
        manager.get_targets_by_user_id(&user.user_id)
    };
    let targets = targets
        .into_iter()
        .filter(|target| {
            include_all
                || (target.status == SpendingTargetStatus::Active
                    && target
                        .period
                        .ending_before
                        .is_none_or(|ending_before| ending_before > Utc::now()))
        })
        .map(|target| spending_target_response(target, state))
        .collect::<Result<Vec<_>>>()?;

    Ok(ListSpendingTargetsHttpResponse { targets })
}

fn revoke_spending_target(
    body: String,
    state: &ServerState,
) -> Result<RevokeSpendingTargetHttpResponse> {
    let request: SpendingTargetIdHttpRequest = serde_json::from_str(&body)?;
    let user = authenticated_user_context(state)?;
    let target_id = resolve_spending_target_id(&request.target_id, &user, state)?;
    let revoked = {
        let mut targets = state
            .spending_targets
            .lock()
            .map_err(|_| anyhow!("spending target manager lock poisoned"))?;
        targets.revoke_target(&target_id)?
    };
    state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?
        .save_spending_target(&revoked)?;

    Ok(RevokeSpendingTargetHttpResponse {
        target: spending_target_response(revoked, state)?,
    })
}

#[cfg(test)]
fn list_budgets(state: &ServerState, include_all: bool) -> Result<ListBudgetsHttpResponse> {
    list_budgets_at(state, &ReadScope::Owner, include_all, Utc::now())
}

fn list_budgets_at(
    state: &ServerState,
    scope: &ReadScope,
    include_all: bool,
    now: DateTime<Utc>,
) -> Result<ListBudgetsHttpResponse> {
    let user = scope.user_context(state)?;
    reconcile_expired_budget_holds_at(state, now)?;
    let budgets = budgets_for_user(&user, scope, state)?;
    let budgets = budgets
        .into_iter()
        .map(|budget| budget.evaluate_at(now).map_err(anyhow::Error::from))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|budget| include_all || budget.availability.is_default_visible())
        .map(|budget| evaluated_budget_response(budget, state))
        .collect::<Result<Vec<_>>>()?;

    Ok(ListBudgetsHttpResponse { budgets })
}

/// The user's budgets, or only one agent's for an agent's own credential.
fn budgets_for_user(
    user: &UserContext,
    scope: &ReadScope,
    state: &ServerState,
) -> Result<Vec<BudgetWithBalance>> {
    let agent_ids = {
        let registration = state
            .registration
            .lock()
            .map_err(|_| anyhow!("registration manager lock poisoned"))?;
        registration
            .agents_for_user(&user.user_id)?
            .into_iter()
            .map(|agent| agent.agent.id)
            .filter(|agent_id| scope.admits_agent(agent_id))
            .collect::<Vec<_>>()
    };
    let manager = state
        .budgets
        .lock()
        .map_err(|_| anyhow!("budget manager lock poisoned"))?;
    let mut budgets = Vec::new();
    for agent_id in agent_ids {
        budgets.extend(manager.get_budgets_by_agent_id(&agent_id));
    }
    Ok(budgets)
}

fn resolve_budget_id_for_user(
    budget_pub_id: &str,
    user: &UserContext,
    scope: &ReadScope,
    state: &ServerState,
) -> Result<BudgetId> {
    budget_id_for_user(budget_pub_id, user, scope, state)?
        .ok_or_else(|| anyhow!("unknown budget id {budget_pub_id}"))
}

fn budget_id_for_user(
    budget_pub_id: &str,
    user: &UserContext,
    scope: &ReadScope,
    state: &ServerState,
) -> Result<Option<BudgetId>> {
    Ok(budgets_for_user(user, scope, state)?
        .into_iter()
        .find(|budget| public_budget_id(&budget.budget.id) == budget_pub_id)
        .map(|budget| budget.budget.id))
}

fn resolve_spending_target_id(
    target_pub_id: &str,
    user: &UserContext,
    state: &ServerState,
) -> Result<SpendingTargetId> {
    let manager = state
        .spending_targets
        .lock()
        .map_err(|_| anyhow!("spending target manager lock poisoned"))?;
    manager
        .get_targets_by_user_id(&user.user_id)
        .into_iter()
        .find(|target| public_spending_target_id(&target.id) == target_pub_id)
        .map(|target| target.id)
        .ok_or_else(|| anyhow!("unknown spending target id {target_pub_id}"))
}

fn revoke_budget(body: String, state: &ServerState) -> Result<RevokeBudgetHttpResponse> {
    let request: BudgetIdHttpRequest = serde_json::from_str(&body)?;
    let user = authenticated_user_context(state)?;
    let budget_id =
        resolve_budget_id_for_user(&request.budget_id, &user, &ReadScope::Owner, state)?;
    let revoked = {
        let mut budgets = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        budgets.revoke_budget(&budget_id)?
    };

    Ok(RevokeBudgetHttpResponse {
        budget: budget_response(revoked, state)?,
    })
}

fn update_budget_limit_at(
    budget_pub_id: &str,
    body: String,
    state: &ServerState,
    now: DateTime<Utc>,
) -> std::result::Result<UpdateBudgetLimitHttpResponse, BudgetVersionHttpError> {
    if !is_valid_public_budget_id(budget_pub_id) {
        return Err(BudgetVersionHttpError::NotFound);
    }
    let request = parse_update_budget_limit_request(&body)?;
    let amount_limit = decimal_amount(
        request.amount_limit.as_deref(),
        "amount_limit",
        "budget update",
    )
    .map_err(|_| BudgetVersionHttpError::InvalidAmount)?;
    let expected_revision = u64::try_from(request.expected_revision)
        .ok()
        .filter(|revision| *revision > 0)
        .ok_or(BudgetVersionHttpError::InvalidRevision)?;

    let authenticated_user =
        authenticated_user(state).map_err(BudgetVersionHttpError::UpdateInternal)?;
    let user = UserContext::new(authenticated_user.id.clone());
    reconcile_expired_budget_holds_at(state, now)
        .map_err(BudgetVersionHttpError::UpdateInternal)?;
    let budget_id = budget_id_for_user(budget_pub_id, &user, &ReadScope::Owner, state)
        .map_err(BudgetVersionHttpError::UpdateInternal)?
        .ok_or(BudgetVersionHttpError::NotFound)?;

    let result = {
        let mut budgets = state.budgets.lock().map_err(|_| {
            BudgetVersionHttpError::UpdateInternal(anyhow!("budget manager lock poisoned"))
        })?;
        budgets.update_limit(
            UpdateBudgetLimitRequest {
                budget_id,
                expected_revision,
                amount_limit,
                actor: authenticated_user.pub_id,
                source: Some(BUDGET_UPDATE_SOURCE.to_string()),
                reason: request.reason,
            },
            now,
        )?
    };

    let spending_target_warnings = spending_target_warnings_for_periods(
        &user,
        std::slice::from_ref(&result.current.budget.period),
        result.current.budget.currency,
        state,
    )
    .map_err(BudgetVersionHttpError::UpdateInternal)?;
    let applied_version = budget_version_http_response(
        result.applied_version,
        Some(result.predecessor_revision),
        result.current.budget.currency,
    );
    let current_budget = budget_response_at(result.current, state, now)
        .map_err(BudgetVersionHttpError::UpdateInternal)?;
    Ok(UpdateBudgetLimitHttpResponse {
        applied_version,
        current_budget,
        idempotent_replay: result.idempotent_replay,
        spending_target_warnings,
    })
}

fn budget_version_history_at(
    budget_pub_id: &str,
    state: &ServerState,
    now: DateTime<Utc>,
) -> std::result::Result<BudgetVersionHistoryHttpResponse, BudgetVersionHttpError> {
    if !is_valid_public_budget_id(budget_pub_id) {
        return Err(BudgetVersionHttpError::NotFound);
    }
    let user = authenticated_user_context(state).map_err(BudgetVersionHttpError::ReadInternal)?;
    reconcile_expired_budget_holds_at(state, now).map_err(BudgetVersionHttpError::ReadInternal)?;
    let budget_id = budget_id_for_user(budget_pub_id, &user, &ReadScope::Owner, state)
        .map_err(BudgetVersionHttpError::ReadInternal)?
        .ok_or(BudgetVersionHttpError::NotFound)?;

    let (current, versions) = {
        let budgets = state.budgets.lock().map_err(|_| {
            BudgetVersionHttpError::ReadInternal(anyhow!("budget manager lock poisoned"))
        })?;
        let current = budgets
            .get_budget_by_id(&budget_id)
            .ok_or(BudgetVersionHttpError::NotFound)?;
        let versions = budgets.get_budget_versions_by_budget_id(&budget_id);
        (current, versions)
    };

    let currency = current.budget.currency;
    Ok(BudgetVersionHistoryHttpResponse {
        current_budget: budget_response_at(current, state, now)
            .map_err(BudgetVersionHttpError::ReadInternal)?,
        versions: versions
            .into_iter()
            .map(|version| {
                let predecessor_revision = version
                    .predecessor_version_id
                    .as_ref()
                    .and_then(|_| version.revision.checked_sub(1));
                budget_version_http_response(version, predecessor_revision, currency)
            })
            .collect(),
    })
}

fn parse_update_budget_limit_request(
    body: &str,
) -> std::result::Result<UpdateBudgetLimitHttpRequest, BudgetVersionHttpError> {
    let value: Value =
        serde_json::from_str(body).map_err(|_| BudgetVersionHttpError::InvalidAmount)?;
    let object = value
        .as_object()
        .ok_or(BudgetVersionHttpError::InvalidAmount)?;
    if !object.get("expected_revision").is_some_and(Value::is_i64) {
        return Err(BudgetVersionHttpError::InvalidRevision);
    }
    let valid_amount = object.get("amount_limit").is_some_and(Value::is_string);
    if !valid_amount {
        return Err(BudgetVersionHttpError::InvalidAmount);
    }
    serde_json::from_value(value).map_err(|_| BudgetVersionHttpError::InvalidAmount)
}

#[cfg(test)]
fn authorize_spend(body: String, state: &ServerState) -> Result<SpendHttpResponse> {
    authorize_spend_at(body, state, Utc::now(), None)
}

fn authorize_spend_at(
    body: String,
    state: &ServerState,
    now: DateTime<Utc>,
    session_id: Option<String>,
) -> Result<SpendHttpResponse> {
    let request: SpendHttpRequest = serde_json::from_str(&body)?;
    let authorization = match evaluate_and_reserve_spend_at(request, state, now, session_id)? {
        SpendAuthorization::Authorized(authorization) => *authorization,
        SpendAuthorization::Response(response) => return Ok(*response),
    };
    Ok(authorized_spend_response(authorization))
}

fn get_spend_approval(
    approval_request_id: Option<&str>,
    scope: &ReadScope,
    state: &ServerState,
) -> Result<SpendApprovalHttpResponse> {
    let approval_request_id: SpendDecisionId = approval_request_id
        .ok_or_else(|| anyhow!("approval_request_id is required"))?
        .parse()
        .with_context(|| "parse approval_request_id")?;
    let user = scope.user_context(state)?;
    let decision = state
        .spend
        .lock()
        .map_err(|_| anyhow!("spend manager lock poisoned"))?
        .decision_record(&approval_request_id)
        .ok_or_else(|| anyhow!("unknown spend approval request"))?;
    if decision.owner_user_id != user.user_id
        || decision.evaluation.decision != Effect::NeedsApproval
        || !scope.admits_account(&decision.request.agent_account_id)
    {
        return Err(anyhow!("unknown spend approval request"));
    }
    let status = approval_status_for_decision(&decision, state)?;
    approval_http_response(&decision, status, state)
}

fn resolve_spend_approval_at(
    body: String,
    state: &ServerState,
    now: DateTime<Utc>,
) -> Result<SpendHttpResponse> {
    reconcile_expired_budget_holds_at(state, now)?;
    let request: ResolveSpendApprovalHttpRequest = serde_json::from_str(&body)?;
    let approval_request_id: SpendDecisionId = request
        .approval_request_id
        .parse()
        .with_context(|| "parse approval_request_id")?;
    let user = authenticated_user_context(state)?;
    let outcome = {
        let mut spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let mut budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        let mut governance = state
            .governance
            .lock()
            .map_err(|_| anyhow!("governance store lock poisoned"))?;
        SpendApprovalService.resolve_human_approval_at(
            user,
            &approval_request_id,
            match request.decision {
                HumanApprovalHttpDecision::Approve => HumanApprovalDecision::Approve,
                HumanApprovalHttpDecision::Deny => HumanApprovalDecision::Deny,
            },
            &mut spend_manager,
            &mut budget_manager,
            &mut *governance,
            now,
        )?
    };

    match outcome {
        SpendAuthorizationOutcome::Approved(approval) => {
            let (account_pub_id, agent_pub_id) = approval_public_ids(&approval, state)?;
            let scope_inputs = stored_spend_scope_inputs(&approval);
            Ok(authorized_spend_response(AuthorizedSpend {
                account_pub_id,
                agent_pub_id,
                approval,
                scope_inputs,
            }))
        }
        SpendAuthorizationOutcome::Rejected(rejection) => {
            let (account_pub_id, agent_pub_id) = rejection_public_ids(&rejection, state)?;
            let scope_inputs = stored_rejection_scope_inputs(&rejection);
            Ok(spend_rejection_response(
                rejection,
                account_pub_id,
                agent_pub_id,
                scope_inputs,
            ))
        }
    }
}

fn authorized_spend_response(authorization: AuthorizedSpend) -> SpendHttpResponse {
    let auth_token_id = authorization.approval.auth_token_id();
    let lease_profile = authorization.approval.lease_profile.clone();
    let authorization_expires_at = authorization.approval.token.expires_at.to_rfc3339();
    let policy_decision = policy_decision_response(&authorization.approval.evaluation.evaluation);
    let approval = approval_for_approved_spend(
        &authorization.approval,
        &authorization.account_pub_id,
        &authorization.agent_pub_id,
    );

    SpendHttpResponse {
        operation_key: authorization.approval.operation_key.clone(),
        task_id: authorization.approval.task_id.clone(),
        reason: authorization.approval.reason.clone(),
        account_id: authorization.account_pub_id,
        agent_id: authorization.agent_pub_id,
        decision_id: authorization.approval.evaluation.decision_id.to_string(),
        decision: public_decision_for_approved_spend(&authorization.approval).to_string(),
        reasons: authorization.approval.evaluation.evaluation.reasons.clone(),
        scope_inputs: authorization.scope_inputs,
        policy_decision,
        approval,
        auth_token_id: Some(auth_token_id),
        execution_scope: authorization.approval.execution_scope.clone(),
        lease_profile,
        authorization_expires_at: Some(authorization_expires_at),
        budget_hold: Some(budget_hold_state_response(
            authorization.approval.budget_reservation.hold,
            authorization.approval.budget_reservation.balance,
        )),
        payment: None,
        revision: authorization.approval.evaluation.revision,
        idempotent_replay: authorization.approval.evaluation.idempotent_replay,
        retry_guidance: authorization.approval.evaluation.retry_guidance.clone(),
        attempt_history: authorization.approval.evaluation.attempt_history.clone(),
    }
}

fn public_decision_for_approved_spend(approval: &ApprovedSpendAuthorization) -> &'static str {
    match approval.evaluation.evaluation.decision {
        Effect::NeedsApproval => "allow",
        decision => effect_name(decision),
    }
}

fn approval_status_for_decision(
    decision: &SpendDecisionRecord,
    state: &ServerState,
) -> Result<&'static str> {
    let history = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?
        .load_spend_attempt_history(&decision.request.agent_id, &decision.operation_key)?;
    Ok(history
        .iter()
        .find(|attempt| attempt.revision == decision.revision)
        .map_or("pending", |attempt| match attempt.final_decision {
            SpendAuthorizationDecision::PendingApproval => "pending",
            SpendAuthorizationDecision::Allowed => "approved",
            SpendAuthorizationDecision::Denied => "denied",
        }))
}

fn approval_http_response(
    decision: &SpendDecisionRecord,
    status: &str,
    state: &ServerState,
) -> Result<SpendApprovalHttpResponse> {
    let (account_pub_id, agent_pub_id) = {
        let registration = state
            .registration
            .lock()
            .map_err(|_| anyhow!("registration manager lock poisoned"))?;
        let account = registration
            .account_for_agent(&decision.request.agent_id)?
            .ok_or_else(|| anyhow!("spend approval account is missing"))?;
        if account.id != decision.request.agent_account_id
            || account.owner_user_id != decision.owner_user_id
        {
            return Err(anyhow!("spend approval account does not match decision"));
        }
        let agent = registration
            .agent_for_id(&decision.request.agent_id)?
            .ok_or_else(|| anyhow!("spend approval agent is missing"))?;
        (account.pub_id, agent.pub_id)
    };
    Ok(approval_review_response(
        decision.id.to_string(),
        status,
        decision.operation_key.clone(),
        account_pub_id,
        agent_pub_id,
        &decision.request,
        policy_decision_response(&decision.evaluation).summary,
        decision.evaluation.reasons.clone(),
    ))
}

fn approval_for_approved_spend(
    approval: &ApprovedSpendAuthorization,
    account_pub_id: &str,
    agent_pub_id: &str,
) -> Option<SpendApprovalHttpResponse> {
    (approval.evaluation.evaluation.decision == Effect::NeedsApproval).then(|| {
        approval_review_response(
            approval.evaluation.decision_id.to_string(),
            "approved",
            approval.operation_key.clone(),
            account_pub_id.to_string(),
            agent_pub_id.to_string(),
            &hubu_core::spend::SpendRequest {
                amount: approval.amount,
                currency: approval.currency,
                owner_user_id: approval.user.user_id.clone(),
                agent_id: approval.agent_id.clone(),
                agent_account_id: approval.agent_account_id.clone(),
                merchant: approval.merchant.clone(),
                execution_scope: approval.execution_scope.clone(),
                category: None,
                task_id: approval.task_id.clone(),
                reason: approval.reason.clone(),
                lease_profile: approval.lease_profile.clone(),
            },
            policy_decision_response(&approval.evaluation.evaluation).summary,
            approval.evaluation.evaluation.reasons.clone(),
        )
    })
}

fn approval_for_rejected_spend(
    rejection: &RejectedSpendAuthorization,
    account_pub_id: &str,
    agent_pub_id: &str,
) -> Option<SpendApprovalHttpResponse> {
    (rejection.evaluation.evaluation.decision == Effect::NeedsApproval).then(|| {
        let status = if rejection.decision == Effect::Deny {
            "denied"
        } else {
            "pending"
        };
        approval_review_response(
            rejection.evaluation.decision_id.to_string(),
            status,
            rejection.operation_key.clone(),
            account_pub_id.to_string(),
            agent_pub_id.to_string(),
            &hubu_core::spend::SpendRequest {
                amount: rejection.amount,
                currency: rejection.currency,
                owner_user_id: rejection.user.user_id.clone(),
                agent_id: rejection.agent_id.clone(),
                agent_account_id: rejection.agent_account_id.clone(),
                merchant: rejection.merchant.clone(),
                execution_scope: rejection.execution_scope.clone(),
                category: None,
                task_id: rejection.task_id.clone(),
                reason: rejection.reason.clone(),
                lease_profile: rejection.lease_profile.clone(),
            },
            policy_decision_response(&rejection.evaluation.evaluation).summary,
            rejection.evaluation.evaluation.reasons.clone(),
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn approval_review_response(
    approval_request_id: String,
    status: &str,
    operation_key: String,
    account_id: String,
    agent_id: String,
    request: &hubu_core::spend::SpendRequest,
    policy_summary: String,
    policy_reasons: Vec<String>,
) -> SpendApprovalHttpResponse {
    SpendApprovalHttpResponse {
        approval_request_id,
        status: status.to_string(),
        review: SpendApprovalReviewHttpResponse {
            operation_key,
            account_id,
            agent_id,
            amount: MoneyHttpResponse::new(request.amount, request.currency),

            currency: request.currency.to_string(),
            merchant: request.merchant.clone(),
            execution_scope: request.execution_scope.clone(),
            lease_profile: request.lease_profile.clone(),
            reason: request.reason.clone(),
            policy_summary,
            policy_reasons,
        },
    }
}

fn approval_public_ids(
    approval: &ApprovedSpendAuthorization,
    state: &ServerState,
) -> Result<(String, String)> {
    public_ids_for_agent_account(&approval.agent_id, &approval.agent_account_id, state)
}

fn rejection_public_ids(
    rejection: &RejectedSpendAuthorization,
    state: &ServerState,
) -> Result<(String, String)> {
    public_ids_for_agent_account(&rejection.agent_id, &rejection.agent_account_id, state)
}

fn public_ids_for_agent_account(
    agent_id: &AgentId,
    agent_account_id: &hubu_common::ids::AgentAccountId,
    state: &ServerState,
) -> Result<(String, String)> {
    let registration = state
        .registration
        .lock()
        .map_err(|_| anyhow!("registration manager lock poisoned"))?;
    let account = registration
        .account_for_agent(agent_id)?
        .ok_or_else(|| anyhow!("spend approval account is missing"))?;
    if &account.id != agent_account_id {
        return Err(anyhow!("spend approval account does not match decision"));
    }
    let agent = registration
        .agent_for_id(agent_id)?
        .ok_or_else(|| anyhow!("spend approval agent is missing"))?;
    Ok((account.pub_id, agent.pub_id))
}

fn stored_spend_scope_inputs(
    approval: &ApprovedSpendAuthorization,
) -> SpendScopeInputsHttpResponse {
    spend_scope_inputs(
        approval.amount.legacy_cents_ceil(),
        approval.currency,
        true,
        approval.merchant.as_deref(),
        None,
        approval.execution_scope.as_ref(),
    )
}

fn stored_rejection_scope_inputs(
    rejection: &RejectedSpendAuthorization,
) -> SpendScopeInputsHttpResponse {
    spend_scope_inputs(
        rejection.amount.legacy_cents_ceil(),
        rejection.currency,
        true,
        rejection.merchant.as_deref(),
        None,
        rejection.execution_scope.as_ref(),
    )
}

fn scope_identity(id: &str, display_name: &str) -> ScopeIdentity {
    ScopeIdentity {
        id: id.to_string(),
        display_name: display_name.to_string(),
    }
}

fn trusted_execution_scope_catalog() -> Vec<ExecutionScope> {
    serde_json::from_str(include_str!(
        "../../../fixtures/execution-scope-catalog-v1.json"
    ))
    .expect("built-in execution scope catalog must match schema v1")
}

fn scope_as_selector(scope: &ExecutionScope) -> ExecutionScopeSelector {
    ExecutionScopeSelector {
        schema_version: scope.schema_version,
        provider: scope.provider.id.clone(),
        executor: scope.executor.id.clone(),
        capability: scope.capability.id.clone(),
        billing_merchant: scope.billing_merchant.id.clone(),
        model: scope.model.clone(),
        image_size: scope.image_size.clone(),
    }
}

fn resolve_requested_execution_scope(
    selector: Option<&ExecutionScopeSelector>,
    legacy_merchant: Option<&str>,
) -> Result<Option<ExecutionScope>> {
    if selector.is_some() && legacy_merchant.is_some() {
        return Err(anyhow!(
            "provide execution_scope or legacy merchant, not both"
        ));
    }
    if let Some(selector) = selector {
        return resolve_execution_scope(selector, &trusted_execution_scope_catalog())
            .map(Some)
            .map_err(|error| anyhow!(error));
    }
    Ok(legacy_merchant.map(legacy_execution_scope))
}

fn legacy_execution_scope(merchant: &str) -> ExecutionScope {
    let merchant = merchant.trim();
    let digest = format!("{:x}", Sha256::digest(merchant.as_bytes()));
    ExecutionScope {
        schema_version: EXECUTION_SCOPE_SCHEMA_VERSION,
        provider: scope_identity("provider:legacy:unresolved", "Legacy unresolved provider"),
        executor: scope_identity("executor:legacy:unresolved", "Legacy unresolved executor"),
        capability: scope_identity(
            "capability:legacy:unresolved",
            "Legacy unresolved capability",
        ),
        billing_merchant: scope_identity(&format!("merchant:legacy:{}", &digest[..16]), merchant),
        model: None,
        image_size: None,
    }
}

#[cfg(test)]
fn spend(body: String, state: &ServerState) -> Result<SpendHttpResponse> {
    spend_at(body, state, Utc::now(), None)
}

fn spend_at(
    body: String,
    state: &ServerState,
    now: DateTime<Utc>,
    session_id: Option<String>,
) -> Result<SpendHttpResponse> {
    let request: SpendHttpRequest = serde_json::from_str(&body)?;
    refuse_unpayable_wallet_spend(&request)?;
    let authorization = match evaluate_and_reserve_spend_at(request, state, now, session_id)? {
        SpendAuthorization::Authorized(authorization) => *authorization,
        SpendAuthorization::Response(response) => return Ok(*response),
    };
    if state
        .spend
        .lock()
        .map_err(|_| anyhow!("spend manager lock poisoned"))?
        .executor_claim_for_operation(
            &authorization.approval.agent_id,
            &authorization.approval.operation_key,
        )
        .is_some()
    {
        return Err(anyhow!(
            "job is already bound to the external executor workflow"
        ));
    }
    let owner = owner_metadata_for_user_id(&authorization.approval.user.user_id, state)?;
    let settlement = submit_authorized_payment(&authorization.approval, state)?;
    let budget_hold = Some(budget_hold_response(settlement.budget_update));
    let payment = Some(PaymentHttpResponse {
        payment_id: settlement.payment.payment_id.to_string(),
        owner_user_id: owner.pub_id,
        owner_user_name: owner.display_name,
        account_id: authorization.account_pub_id.clone(),
        status: payment_status_name(settlement.payment.status).to_string(),
        ledger_transaction_id: settlement
            .payment
            .ledger_transaction_id
            .map(|id| id.to_string()),
        rail_reference: settlement.payment.rail_reference,
        failure_reason: settlement.payment.failure_reason,
    });
    let auth_token_id = authorization.approval.auth_token_id();
    let lease_profile = authorization.approval.lease_profile.clone();
    let authorization_expires_at = authorization.approval.token.expires_at.to_rfc3339();
    let policy_decision = policy_decision_response(&authorization.approval.evaluation.evaluation);
    let approval = approval_for_approved_spend(
        &authorization.approval,
        &authorization.account_pub_id,
        &authorization.agent_pub_id,
    );

    Ok(SpendHttpResponse {
        operation_key: authorization.approval.operation_key.clone(),
        task_id: authorization.approval.task_id.clone(),
        reason: authorization.approval.reason.clone(),
        account_id: authorization.account_pub_id,
        agent_id: authorization.agent_pub_id,
        decision_id: authorization.approval.evaluation.decision_id.to_string(),
        decision: public_decision_for_approved_spend(&authorization.approval).to_string(),
        reasons: authorization.approval.evaluation.evaluation.reasons.clone(),
        scope_inputs: authorization.scope_inputs,
        policy_decision,
        approval,
        auth_token_id: Some(auth_token_id),
        execution_scope: authorization.approval.execution_scope.clone(),
        lease_profile,
        authorization_expires_at: Some(authorization_expires_at),
        budget_hold,
        payment,
        revision: authorization.approval.evaluation.revision,
        idempotent_replay: authorization.approval.evaluation.idempotent_replay,
        retry_guidance: authorization.approval.evaluation.retry_guidance.clone(),
        attempt_history: authorization.approval.evaluation.attempt_history.clone(),
    })
}

/// Resolve, validate and claim reject the retired v4.3 identity with one
/// explicit v4.4 error. The field names are rejected by presence, including an
/// explicit JSON `null`, which serde would otherwise read as an absent value;
/// the flattened claim/validate body would otherwise ignore them silently.
fn reject_retired_executor_identity(body: &str) -> Result<()> {
    let value: Value = serde_json::from_str(body)?;
    let retired = value.as_object().is_some_and(|object| {
        LEGACY_FINALIZATION_FIELDS
            .iter()
            .any(|field| object.contains_key(*field))
    });
    if retired {
        return Err(anyhow!(
            "{EXECUTOR_CONTRACT} resolve, validate and claim requests are identified by spend_auth_token_id; the retired v4.3 identity fields operation_key and agent_id are no longer accepted"
        ));
    }
    Ok(())
}

fn validate_executor_spend(body: String, state: &ServerState) -> Result<ExecutorSpendHttpResponse> {
    reject_retired_executor_identity(&body)?;
    let request: ExecutorSpendClaimHttpRequest = serde_json::from_str(&body)?;
    let validated = validate_executor_spend_request(request.spend, state)?;
    Ok(executor_spend_response(&validated))
}

fn resolve_executor_spend(body: String, state: &ServerState) -> Result<ExecutorSpendHttpResponse> {
    reject_retired_executor_identity(&body)?;
    let request: ExecutorSpendResolveHttpRequest = serde_json::from_str(&body)?;
    let token_id: SpendAuthTokenId = request
        .spend_auth_token_id
        .parse()
        .with_context(|| "parse spend_auth_token_id")?;
    let user = authenticated_user_context(state)?;

    let (token, decision) = {
        let spend = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let token = spend
            .auth_token_record(&token_id)
            .ok_or_else(|| anyhow!("unknown spend auth token"))?;
        if token.owner_user_id != user.user_id {
            return Err(anyhow!("spend authorization belongs to another owner"));
        }
        if token.revoked_at.is_some() {
            return Err(anyhow!("spend auth token is revoked"));
        }
        if token.used_at.is_some() {
            return Err(anyhow!("spend auth token is already used"));
        }
        if token.expires_at <= Utc::now() {
            return Err(anyhow!("spend auth token is expired"));
        }
        let decision = spend
            .decision_record(&token.spend_decision_id)
            .ok_or_else(|| anyhow!("spend decision is missing"))?;
        if decision.owner_user_id != user.user_id {
            return Err(anyhow!("spend authorization is not active"));
        }
        (token, decision)
    };

    let (account, agent_pub_id) = {
        let registration = state
            .registration
            .lock()
            .map_err(|_| anyhow!("registration manager lock poisoned"))?;
        let account = registration
            .account_for_agent(&decision.request.agent_id)?
            .ok_or_else(|| anyhow!("spend authorization agent account is missing"))?;
        let agent = registration
            .agent_for_id(&decision.request.agent_id)?
            .ok_or_else(|| anyhow!("spend authorization agent is missing"))?;
        (account, agent.pub_id)
    };
    if account.id != decision.request.agent_account_id {
        return Err(anyhow!(
            "spend authorization account does not match decision"
        ));
    }

    let (budget_hold, budget_balance) = {
        let budgets = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        let hold = budgets
            .get_budget_hold_by_spend_decision(&decision.id)
            .ok_or_else(|| anyhow!("spend authorization does not have a budget hold"))?;
        if !matches!(hold.status, BudgetHoldStatus::Frozen) || hold.executor_claim_id.is_some() {
            return Err(anyhow!("spend authorization budget hold is not available"));
        }
        if !budgets
            .get_budget_by_id(&hold.budget_id)
            .is_some_and(|budget| budget.budget.agent_id == decision.request.agent_id)
        {
            return Err(anyhow!("spend authorization hold belongs to another agent"));
        }
        let balance = budgets
            .get_budget_balance(&hold.budget_id)
            .ok_or_else(|| anyhow!("spend authorization budget balance is missing"))?;
        (hold, balance)
    };

    let validated = ValidatedExecutorSpend {
        reason: decision.request.reason.clone(),
        lease_profile: decision.request.lease_profile.clone(),
        status: "available".to_string(),
        request: ExecutorSpendHttpRequest::authoritative(
            &decision,
            token.id.to_string(),
            agent_pub_id.clone(),
            account.pub_id.clone(),
        ),
        authorized_amount: decision.request.amount,
        account_pub_id: account.pub_id,
        agent_pub_id,
        token_id: token.id.clone(),
        validation: hubu_core::spend::ValidatedSpendAuthorization {
            spend_auth_token_id: token.id,
            owner_user_id: token.owner_user_id,
            spend_decision_id: token.spend_decision_id,
            expires_at: token.expires_at,
        },
        budget_hold,
        budget_balance,
    };
    log_event(
        "info",
        "executor_spend_resolved",
        json!({
            "spend_auth_token_id": validated.token_id.to_string(),
            "decision_id": validated.validation.spend_decision_id.to_string(),
            "account_pub_id": validated.account_pub_id,
            "agent_pub_id": validated.agent_pub_id,
        }),
    );
    Ok(executor_spend_response(&validated))
}

fn claim_executor_spend(
    body: String,
    state: &ServerState,
) -> Result<ExecutorSpendClaimHttpResponse> {
    reject_retired_executor_identity(&body)?;
    let request: ExecutorSpendClaimHttpRequest = serde_json::from_str(&body)?;
    let mut resolved = resolve_executor_spend_request(request.spend, state)?;
    let (operation_key, _, _) = {
        let spend = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        apply_authoritative_executor_identity(&mut resolved, &spend)?
    };
    let target = request
        .target
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("executor claim requires target"))?;
    let cost_hash = request
        .cost_hash
        .filter(|hash| grant::is_hex(hash, 32))
        .ok_or_else(|| anyhow!("executor claim requires cost_hash (lowercase SHA-256 hex)"))?;
    let authorization = resolved.payment_validation_request();
    // Serialize issuance with retries so even a concurrent lost-response
    // replay gets the original nonce, deadline, target and cost binding.
    let mut grants = state
        .grants
        .lock()
        .map_err(|_| anyhow!("grant cache lock poisoned"))?;
    let claim_state = {
        let mut spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let mut budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        let mut governance = state
            .governance
            .lock()
            .map_err(|_| anyhow!("governance store lock poisoned"))?;
        ExecutorClaimService.claim(
            ClaimExecutorSpendRequest {
                authorization,
                operation_key,
            },
            &mut spend_manager,
            &mut budget_manager,
            &mut *governance,
        )?
    };
    let spend = executor_spend_response(&executor_spend_from_claim_state(&claim_state, state)?);
    let mut response = executor_claim_response(&claim_state.claim, spend, state)?;
    let now = Utc::now();
    grants.retain(|_, (expiry, _)| *expiry > now);
    if response.status == "claimed" {
        let spend = &response.spend;
        let hash = grant::scope_hash(&spend.execution_scope, &cost_hash);
        if claim_state.idempotent_replay {
            if let Some((_, original)) = grants.get(&response.claim_id) {
                if original.grant.target != target || original.grant.scope_hash != hash {
                    return Err(anyhow!(
                        "executor claim target or cost_hash differs from original claim"
                    ));
                }
                response.signed = Some(original.clone());
            }
        } else {
            let expires = claim_state
                .claim
                .expires_at
                .min(claim_state.claim.claimed_at + chrono::Duration::minutes(10));
            let signed = state.bootstrap.sign_grant(Grant {
                grant_version: String::new(),
                stack_run_id: String::new(),
                nonce: String::new(),
                spend_auth_token_id: spend.spend_auth_token_id.clone(),
                claim_id: response.claim_id.clone(),
                account_id: spend.account_id.clone(),
                agent_id: spend.agent_id.clone(),
                operation_key: format!("hubu-decision:{}", spend.decision_id),
                target,
                max_amount: grant::Amount {
                    units: spend.amount.units.clone(),
                    scale: spend.amount.scale,
                    currency: spend.amount.currency.clone(),
                },
                scope_hash: hash,
                expires_at: expires.to_rfc3339(),
            })?;
            state
                .governance
                .lock()
                .map_err(|_| anyhow!("governance store lock poisoned"))?
                .bind_executor_grant(&response.claim_id, &signed.digest())?;
            grants.insert(response.claim_id.clone(), (expires, signed.clone()));
            response.signed = Some(signed);
        }
    }
    Ok(response)
}

/// Backend-only cancellation. The private operation key is an operation-scoped
/// capability retained by the router, never an agent-facing MCP argument.
fn void_unclaimed_authorization(body: String, state: &ServerState) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        spend_auth_token_id: String,
        account_id: String,
        operation_key: String,
    }
    let request: Request = serde_json::from_str(&body)?;
    let user = authenticated_user_context(state)?;
    let account = state
        .registration
        .lock()
        .map_err(|_| anyhow!("registration lock poisoned"))?
        .account_for_pub_id(&request.account_id)?
        .ok_or_else(|| anyhow!("unknown owned account"))?;
    if account.owner_user_id != user.user_id {
        return Err(anyhow!("unknown owned account"));
    }
    let token = request.spend_auth_token_id.parse()?;
    let mut spend = state
        .spend
        .lock()
        .map_err(|_| anyhow!("spend lock poisoned"))?;
    let mut budgets = state
        .budgets
        .lock()
        .map_err(|_| anyhow!("budget lock poisoned"))?;
    let mut repository = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance lock poisoned"))?;
    let result = ExecutorClaimService.void_unclaimed(
        &user.user_id,
        &account.id,
        &token,
        &request.operation_key,
        &mut spend,
        &mut budgets,
        &mut repository,
    )?;
    Ok(
        json!({"status":"released", "reason":"executor_rejected_before_claim",
        "decision_id": result.token.spend_decision_id,
        "idempotent_replay": result.idempotent_replay}),
    )
}

fn inspect_executor_poll(
    query: &HashMap<String, String>,
    state: &ServerState,
) -> Result<ExecutorSpendClaimHttpResponse> {
    let nonce = query
        .get("poll_nonce")
        .filter(|v| grant::is_hex(v, 16))
        .ok_or_else(|| anyhow!("invalid poll_nonce"))?;
    let operation = query
        .get("operation_hash")
        .filter(|v| grant::is_hex(v, 32))
        .ok_or_else(|| anyhow!("invalid operation_hash"))?;
    let mut response = get_executor_claim(query.get("claim_id").map(String::as_str), state)?;
    if response.status == "claimed"
        && !response.reconciliation_required
        && response.finalized_at.is_none()
        && response.reconciled_at.is_none()
    {
        let now = Utc::now();
        let active = state
            .governance
            .lock()
            .map_err(|_| anyhow!("governance store lock poisoned"))?
            .active_executor_grant(&response.claim_id, &response.spend.spend_auth_token_id, now)?;
        if let Some((grant_hash, lease)) = active {
            response.poll_inspection = Some(state.bootstrap.sign_poll_inspection(
                response.claim_id.clone(),
                grant_hash,
                operation.clone(),
                nonce.clone(),
                lease,
                now,
            )?);
        }
    }
    Ok(response)
}

fn get_executor_claim(
    claim_id: Option<&str>,
    state: &ServerState,
) -> Result<ExecutorSpendClaimHttpResponse> {
    let claim_id = claim_id
        .ok_or_else(|| anyhow!("claim status lookup requires claim_id"))?
        .parse::<SpendExecutorClaimId>()
        .with_context(|| "parse executor spend claim_id")?;
    let user = authenticated_user_context(state)?;
    let claim_state = {
        let spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        ExecutorClaimService.get(&claim_id, &user.user_id, &spend_manager, &budget_manager)?
    };
    executor_claim_http_response(&claim_state, state)
}

fn list_executor_claims_requiring_reconciliation(
    state: &ServerState,
) -> Result<ExecutorClaimsHttpResponse> {
    let user = authenticated_user_context(state)?;
    let claims = {
        let spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        ExecutorClaimService.list_requiring_reconciliation(
            &user.user_id,
            Utc::now(),
            &spend_manager,
            &budget_manager,
        )?
    };
    let claims = claims
        .iter()
        .map(|claim| executor_claim_http_response(claim, state))
        .collect::<Result<Vec<_>>>()?;
    Ok(ExecutorClaimsHttpResponse { claims })
}

fn finalize_executor_spend(
    body: String,
    state: &ServerState,
    vendor_billed: bool,
) -> Result<Value> {
    match ExecutorSpendFinalizationHttpRequest::parse(&body)? {
        ExecutorSpendFinalizationHttpRequest::Executor(request) if vendor_billed => {
            settle_executor_spend_request(request, state).map(to_json)
        }
        ExecutorSpendFinalizationHttpRequest::Executor(request) => {
            release_executor_spend_request(request, state).map(to_json)
        }
        ExecutorSpendFinalizationHttpRequest::Reconciliation(request) => {
            reconcile_executor_claim(request, state, vendor_billed).map(to_json)
        }
    }
}

fn reconcile_executor_claim(
    request: ExecutorClaimReconciliationHttpRequest,
    state: &ServerState,
    vendor_billed: bool,
) -> Result<ExecutorSpendClaimHttpResponse> {
    let user = authenticated_user_context(state)?;
    let claim_id = request
        .claim_id
        .parse::<SpendExecutorClaimId>()
        .with_context(|| "parse executor spend claim_id")?;
    let outcome = if vendor_billed {
        ExecutorClaimReconciliationOutcome::VendorBilled
    } else {
        ExecutorClaimReconciliationOutcome::VendorDidNotBill
    };
    let claim_state = {
        let mut spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let mut budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        let mut governance = state
            .governance
            .lock()
            .map_err(|_| anyhow!("governance store lock poisoned"))?;
        ExecutorClaimService.reconcile(
            ReconcileExecutorClaimRequest {
                claim_id,
                owner_user_id: user.user_id,
                provider_reference: request.provider_reference,
                evidence: request.evidence,
                outcome,
                receipt: request.receipt,
            },
            Utc::now(),
            &mut spend_manager,
            &mut budget_manager,
            &mut *governance,
        )?
    };
    executor_claim_http_response(&claim_state, state)
}

fn executor_claim_http_response(
    claim_state: &ExecutorClaimState,
    state: &ServerState,
) -> Result<ExecutorSpendClaimHttpResponse> {
    let validated = executor_spend_from_claim_state(claim_state, state)?;
    executor_claim_response(
        &claim_state.claim,
        executor_spend_response(&validated),
        state,
    )
}

#[cfg(test)]
fn settle_executor_spend(
    body: String,
    state: &ServerState,
) -> Result<ExecutorSpendSettlementHttpResponse> {
    match ExecutorSpendFinalizationHttpRequest::parse(&body)? {
        ExecutorSpendFinalizationHttpRequest::Executor(request) => {
            settle_executor_spend_request(request, state)
        }
        ExecutorSpendFinalizationHttpRequest::Reconciliation(_) => Err(anyhow!(
            "human reconciliation requires the reconciliation capability"
        )),
    }
}

fn settle_executor_spend_request(
    request: ExecutorSpendFinalizeHttpRequest,
    state: &ServerState,
) -> Result<ExecutorSpendSettlementHttpResponse> {
    let user = authenticated_user_context(state)?;
    let receipt = request
        .receipt
        .clone()
        .ok_or_else(|| anyhow!("billed executor settlement requires a provider receipt"))?;
    let finalization_request = executor_claim_validation_request(request, &user, state)?;
    let claim_request = SettleExecutorClaimRequest {
        owner_user_id: finalization_request.owner_user_id,
        agent_id: finalization_request.agent_id,
        operation_key: finalization_request.operation_key,
        receipt,
    };
    let claim_state = {
        let mut spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let mut budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        let mut governance = state
            .governance
            .lock()
            .map_err(|_| anyhow!("governance store lock poisoned"))?;
        ExecutorClaimService.settle(
            claim_request,
            Utc::now(),
            &mut spend_manager,
            &mut budget_manager,
            &mut *governance,
        )?
    };
    let validated = executor_spend_from_claim_state(&claim_state, state)?;
    let settlement_id = claim_state
        .claim
        .settlement_id
        .clone()
        .ok_or_else(|| anyhow!("settled executor claim is missing settlement id"))?;
    let receipt = claim_state
        .settlement_receipt
        .as_ref()
        .ok_or_else(|| anyhow!("settled executor claim is missing provider receipt"))?;

    Ok(ExecutorSpendSettlementHttpResponse {
        settlement_id: settlement_id.to_string(),
        claim_id: claim_state.claim.id.to_string(),
        status: executor_claim_status_name(&claim_state.claim.status).to_string(),
        receipt: ExecutorSpendSettlementReceiptHttpResponse {
            authorized_max: MoneyHttpResponse::new(receipt.authorized_max, receipt.currency),
            budget_charge: MoneyHttpResponse::new(receipt.budget_charge, receipt.currency),
            released_amount: MoneyHttpResponse::new(receipt.released_amount, receipt.currency),
            overrun_amount: MoneyHttpResponse::new(receipt.overrun_amount, receipt.currency),

            actual_vendor_cost: receipt.receipt.actual_vendor_cost.clone(),
            settlement_amount: receipt.receipt.actual_vendor_cost.clone(),
            cost_basis: receipt.receipt.cost_basis,
            provider_actual_cost: (receipt.receipt.cost_basis
                == hubu_core::spend::SettlementCostBasis::ProviderReported)
                .then(|| receipt.receipt.actual_vendor_cost.clone()),

            currency: receipt.currency.to_string(),
            provider_request_id: receipt.receipt.provider_request_id.clone(),
            price_model_snapshot: receipt.receipt.price_model_snapshot.clone(),
            artifact_reference: receipt.receipt.artifact_reference.clone(),
            created_at: receipt.created_at.to_rfc3339(),
        },
        spend: executor_spend_response(&validated),
    })
}

#[cfg(test)]
fn release_executor_spend(
    body: String,
    state: &ServerState,
) -> Result<ExecutorSpendClaimHttpResponse> {
    match ExecutorSpendFinalizationHttpRequest::parse(&body)? {
        ExecutorSpendFinalizationHttpRequest::Executor(request) => {
            release_executor_spend_request(request, state)
        }
        ExecutorSpendFinalizationHttpRequest::Reconciliation(_) => Err(anyhow!(
            "human reconciliation requires the reconciliation capability"
        )),
    }
}

fn release_executor_spend_request(
    request: ExecutorSpendFinalizeHttpRequest,
    state: &ServerState,
) -> Result<ExecutorSpendClaimHttpResponse> {
    if request.receipt.is_some() {
        return Err(anyhow!(
            "unbilled executor release cannot include a provider receipt"
        ));
    }
    let user = authenticated_user_context(state)?;
    let claim_request = executor_claim_validation_request(request, &user, state)?;
    let claim_state = {
        let mut spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let mut budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        let mut governance = state
            .governance
            .lock()
            .map_err(|_| anyhow!("governance store lock poisoned"))?;
        ExecutorClaimService.release(
            claim_request,
            Utc::now(),
            &mut spend_manager,
            &mut budget_manager,
            &mut *governance,
        )?
    };
    executor_claim_http_response(&claim_state, state)
}

struct ValidatedExecutorSpend {
    reason: String,
    lease_profile: String,
    status: String,
    request: ExecutorSpendHttpRequest,
    /// The exact authorized amount, whatever the request's contract version.
    authorized_amount: Amount,
    account_pub_id: String,
    agent_pub_id: String,
    token_id: SpendAuthTokenId,
    validation: hubu_core::spend::ValidatedSpendAuthorization,
    budget_hold: BudgetHold,
    budget_balance: hubu_core::budget::BudgetBalance,
}

struct ResolvedExecutorSpend {
    request: ExecutorSpendHttpRequest,
    /// The request's amount as its contract version defines it.
    wire_amount: ExecutorWireAmount,
    /// Set after matching the exact amount and currency of the authorization.
    authorized_amount: Option<Amount>,
    account_pub_id: String,
    agent_pub_id: String,
    token_id: SpendAuthTokenId,
    owner_user_id: UserId,
    agent_id: AgentId,
    agent_account_id: hubu_common::ids::AgentAccountId,
}

impl ResolvedExecutorSpend {
    fn payment_validation_request(&self) -> SpendPaymentValidationRequest {
        SpendPaymentValidationRequest {
            spend_auth_token_id: self.token_id.clone(),
            owner_user_id: self.owner_user_id.clone(),
            agent_id: self.agent_id.clone(),
            agent_account_id: self.agent_account_id.clone(),
            amount: self.wire_amount.amount,
            currency: self.wire_amount.currency,
            merchant: self.request.merchant.clone(),
            execution_scope: self.request.execution_scope.clone(),
            task_id: self.request.task_id.clone(),
        }
    }

    fn into_validated(
        self,
        reason: String,
        lease_profile: String,
        validation: hubu_core::spend::ValidatedSpendAuthorization,
        budget_hold: BudgetHold,
        budget_balance: hubu_core::budget::BudgetBalance,
    ) -> ValidatedExecutorSpend {
        ValidatedExecutorSpend {
            reason,
            lease_profile,
            status: "available".to_string(),
            request: self.request,
            authorized_amount: self.authorized_amount.unwrap_or(budget_hold.amount),
            account_pub_id: self.account_pub_id,
            agent_pub_id: self.agent_pub_id,
            token_id: self.token_id,
            validation,
            budget_hold,
            budget_balance,
        }
    }
}

fn apply_authoritative_executor_identity(
    resolved: &mut ResolvedExecutorSpend,
    spend: &SpendManager,
) -> Result<(String, String, String)> {
    let token = spend
        .auth_token_record(&resolved.token_id)
        .ok_or_else(|| anyhow!("unknown spend auth token"))?;
    let decision = spend
        .decision_record(&token.spend_decision_id)
        .ok_or_else(|| anyhow!("spend decision is missing"))?;
    if resolved.request.task_id.is_some() && resolved.request.task_id != decision.request.task_id {
        return Err(anyhow!(
            "executor task_id assertion does not match the authoritative authorization"
        ));
    }
    resolved.request.task_id = decision.request.task_id.clone();
    if resolved.wire_amount.amount != decision.request.amount
        || resolved.wire_amount.currency != decision.request.currency
    {
        return Err(hubu_core::spend::SpendError::PaymentRequestMismatch.into());
    }
    if let Some(asserted) = resolved.request.currency.as_deref() {
        let asserted = asserted
            .trim()
            .to_ascii_lowercase()
            .parse::<Currency>()
            .map_err(|error| anyhow!(error))?;
        if asserted != decision.request.currency {
            return Err(hubu_core::spend::SpendError::PaymentRequestMismatch.into());
        }
    }
    resolved.authorized_amount = Some(decision.request.amount);
    Ok((
        decision.operation_key.clone(),
        decision.request.reason.clone(),
        decision.request.lease_profile.clone(),
    ))
}

fn resolve_executor_spend_request(
    mut request: ExecutorSpendHttpRequest,
    state: &ServerState,
) -> Result<ResolvedExecutorSpend> {
    let wire_amount = request.wire_amount()?;
    reconcile_expired_budget_holds(state)?;
    request.execution_scope = match request.execution_scope.as_ref() {
        Some(scope) => {
            if request.merchant.is_some() {
                return Err(anyhow!(
                    "provide execution_scope or legacy merchant, not both"
                ));
            }
            let canonical = resolve_execution_scope(
                &scope_as_selector(scope),
                &trusted_execution_scope_catalog(),
            )
            .map_err(|error| anyhow!(error))?;
            if canonical != *scope {
                return Err(anyhow!(
                    "executor execution_scope must exactly match the canonical authorization scope"
                ));
            }
            Some(canonical)
        }
        None => resolve_requested_execution_scope(None, request.merchant.as_deref())?,
    };

    let user = authenticated_user_context(state)?;
    let spend_request = SpendHttpRequest {
        operation_key: None,
        agent_id: request.agent_id.clone(),
        account_id: request.account_id.clone(),

        amount: None,
        currency: request.currency.clone(),
        reason: "executor authorization snapshot lookup".to_string(),
        task_id: FieldPresence::Missing,
        merchant: request.merchant.clone(),
        execution_scope: request.execution_scope.as_ref().map(scope_as_selector),
        lease_profile: None,
    };
    let account = resolve_agent_account_for_spend(&spend_request, &user, state)?;
    let account_pub_id = account.pub_id.clone();
    let agent_id = account.agent_id.clone();
    let agent_pub_id = registration_agent_pub_id(&agent_id, state)?;
    let token_id: SpendAuthTokenId = request
        .spend_auth_token_id
        .parse()
        .with_context(|| "parse spend_auth_token_id")?;

    Ok(ResolvedExecutorSpend {
        request,
        wire_amount,
        authorized_amount: None,
        account_pub_id,
        agent_pub_id,
        token_id,
        owner_user_id: user.user_id,
        agent_id,
        agent_account_id: account.id,
    })
}

fn validate_executor_spend_request(
    request: ExecutorSpendHttpRequest,
    state: &ServerState,
) -> Result<ValidatedExecutorSpend> {
    let mut resolved = resolve_executor_spend_request(request, state)?;
    let (validation, reason, lease_profile) = {
        let spend = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let (_, reason, lease_profile) =
            apply_authoritative_executor_identity(&mut resolved, &spend)?;
        let validation =
            spend.validate_auth_token_for_payment(&resolved.payment_validation_request())?;
        (validation, reason, lease_profile)
    };

    let (budget_hold, budget_balance) = {
        let budgets = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        let budget_hold = budgets
            .get_budget_hold_by_spend_decision(&validation.spend_decision_id)
            .ok_or_else(|| anyhow!("spend authorization does not have a budget hold"))?;
        if !budgets
            .get_budget_by_id(&budget_hold.budget_id)
            .is_some_and(|budget| budget.budget.agent_id == resolved.agent_id)
        {
            return Err(anyhow!(
                "spend authorization hold does not belong to the authorized agent"
            ));
        }
        if !matches!(budget_hold.status, BudgetHoldStatus::Frozen) {
            return Err(anyhow!("spend authorization budget hold is not frozen"));
        }
        let budget_balance = budgets
            .get_budget_balance(&budget_hold.budget_id)
            .ok_or_else(|| anyhow!("spend authorization budget balance is missing"))?;
        (budget_hold, budget_balance)
    };

    log_event(
        "info",
        "executor_spend_validated",
        json!({
            "spend_auth_token_id": resolved.token_id.to_string(),
            "decision_id": validation.spend_decision_id.to_string(),
            "hold_id": budget_hold.id.to_string(),
            "account_pub_id": resolved.account_pub_id,
            "agent_pub_id": resolved.agent_pub_id,
            "amount": budget_hold.amount,
            "currency": budget_hold.currency,
            "merchant": resolved.request.merchant.clone(),
            "task_id": resolved.request.task_id.clone(),
        }),
    );

    Ok(resolved.into_validated(
        reason,
        lease_profile,
        validation,
        budget_hold,
        budget_balance,
    ))
}

fn executor_claim_validation_request(
    request: ExecutorSpendFinalizeHttpRequest,
    user: &UserContext,
    state: &ServerState,
) -> Result<FinalizeExecutorClaimRequest> {
    let ExecutorFinalizationIdentity::Claim(claim_id) = request.identity;
    let claim_id = claim_id
        .trim()
        .parse::<SpendExecutorClaimId>()
        .with_context(|| "parse executor spend claim_id")?;
    let (agent_id, operation_key) = {
        let spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        // The owner-scoped lookup reports another owner's claim as unknown.
        let claim_state =
            ExecutorClaimService.get(&claim_id, &user.user_id, &spend_manager, &budget_manager)?;
        (claim_state.claim.agent_id, claim_state.claim.operation_key)
    };
    Ok(FinalizeExecutorClaimRequest {
        owner_user_id: user.user_id.clone(),
        agent_id,
        operation_key,
    })
}

fn executor_spend_from_claim_state(
    claim_state: &ExecutorClaimState,
    state: &ServerState,
) -> Result<ValidatedExecutorSpend> {
    let (account, agent_pub_id) = {
        let registration = state
            .registration
            .lock()
            .map_err(|_| anyhow!("registration manager lock poisoned"))?;
        let account = registration
            .account_for_agent(&claim_state.decision.request.agent_id)?
            .ok_or_else(|| anyhow!("executor claim agent account is missing"))?;
        let agent = registration
            .agent_for_id(&claim_state.decision.request.agent_id)?
            .ok_or_else(|| anyhow!("executor claim agent is missing"))?;
        (account, agent.pub_id)
    };
    if account.id != claim_state.decision.request.agent_account_id {
        return Err(anyhow!(
            "executor claim account does not match spend decision"
        ));
    }

    Ok(ValidatedExecutorSpend {
        reason: claim_state.decision.request.reason.clone(),
        lease_profile: claim_state.decision.request.lease_profile.clone(),
        status: executor_claim_status_name(&claim_state.claim.status).to_string(),
        request: ExecutorSpendHttpRequest::authoritative(
            &claim_state.decision,
            claim_state.token.id.to_string(),
            agent_pub_id.clone(),
            account.pub_id.clone(),
        ),
        authorized_amount: claim_state.decision.request.amount,
        account_pub_id: account.pub_id,
        agent_pub_id,
        token_id: claim_state.token.id.clone(),
        validation: claim_state.authorization.clone(),
        budget_hold: claim_state.budget_hold.clone(),
        budget_balance: claim_state.budget_balance.clone(),
    })
}

fn executor_claim_response(
    claim: &SpendExecutorClaimRecord,
    spend: ExecutorSpendHttpResponse,
    state: &ServerState,
) -> Result<ExecutorSpendClaimHttpResponse> {
    let reconciled_by_user_id = claim
        .reconciled_by_user_id
        .as_ref()
        .map(|user_id| owner_metadata_for_user_id(user_id, state).map(|owner| owner.pub_id))
        .transpose()?;
    let reconciliation_outcome = if claim.reconciled_at.is_some() {
        Some(match claim.status {
            SpendExecutorClaimStatus::Settled => "vendor_billed".to_string(),
            SpendExecutorClaimStatus::Released => "vendor_did_not_bill".to_string(),
            SpendExecutorClaimStatus::Claimed => {
                return Err(anyhow!("reconciled executor claim is not finalized"));
            }
        })
    } else {
        None
    };
    Ok(ExecutorSpendClaimHttpResponse {
        signed: None,
        poll_inspection: None,
        claim_id: claim.id.to_string(),
        lease_profile: claim.lease_profile.clone(),
        status: executor_claim_status_name(&claim.status).to_string(),
        claimed_at: claim.claimed_at.to_rfc3339(),
        claim_expires_at: claim.expires_at.to_rfc3339(),
        finalized_at: claim.finalized_at.map(|timestamp| timestamp.to_rfc3339()),
        settlement_id: claim.settlement_id.as_ref().map(ToString::to_string),
        reconciliation_required: matches!(claim.status, SpendExecutorClaimStatus::Claimed)
            && claim.expires_at <= Utc::now(),
        reconciliation_outcome,
        provider_reference: claim.provider_reference.clone(),
        evidence: claim.reconciliation_evidence.clone(),
        reconciled_at: claim.reconciled_at.map(|timestamp| timestamp.to_rfc3339()),
        reconciled_by_user_id,
        spend,
    })
}

fn executor_claim_status_name(status: &SpendExecutorClaimStatus) -> &'static str {
    match status {
        SpendExecutorClaimStatus::Claimed => "claimed",
        SpendExecutorClaimStatus::Settled => "settled",
        SpendExecutorClaimStatus::Released => "released",
    }
}

fn executor_spend_response(validated: &ValidatedExecutorSpend) -> ExecutorSpendHttpResponse {
    executor_spend_response_with_hold(
        validated,
        validated.budget_hold.clone(),
        validated.budget_balance.clone(),
    )
}

fn executor_spend_response_with_hold(
    validated: &ValidatedExecutorSpend,
    hold: BudgetHold,
    balance: hubu_core::budget::BudgetBalance,
) -> ExecutorSpendHttpResponse {
    ExecutorSpendHttpResponse {
        reason: validated.reason.clone(),
        spend_auth_token_id: validated.token_id.to_string(),
        decision_id: validated.validation.spend_decision_id.to_string(),
        account_id: validated.account_pub_id.clone(),
        agent_id: validated.agent_pub_id.clone(),
        amount: MoneyHttpResponse::new(validated.authorized_amount, hold.currency),
        amount_cents: validated.authorized_amount.legacy_cents_ceil(),
        currency: hold.currency.to_string(),
        merchant: validated.request.merchant.clone(),
        execution_scope: validated.request.execution_scope.clone(),
        task_id: validated.request.task_id.clone(),
        lease_profile: validated.lease_profile.clone(),
        status: validated.status.clone(),
        expires_at: validated.validation.expires_at.to_rfc3339(),
        budget_hold: budget_hold_state_response(hold, balance),
    }
}

struct AuthorizedSpend {
    account_pub_id: String,
    agent_pub_id: String,
    approval: ApprovedSpendAuthorization,
    scope_inputs: SpendScopeInputsHttpResponse,
}

enum SpendAuthorization {
    Authorized(Box<AuthorizedSpend>),
    Response(Box<SpendHttpResponse>),
}

fn evaluate_and_reserve_spend_at(
    mut request: SpendHttpRequest,
    state: &ServerState,
    now: DateTime<Utc>,
    session_id: Option<String>,
) -> Result<SpendAuthorization> {
    reconcile_expired_budget_holds_at(state, now)?;

    let user = authenticated_user_context(state)?;
    let operation_key = request
        .operation_key
        .take()
        .map(|operation_key| operation_key.trim().to_string())
        .filter(|operation_key| !operation_key.is_empty())
        .ok_or_else(|| anyhow!("spend operation_key is required"))?;
    let reason = request.reason.trim().to_string();
    if reason.is_empty() || reason.len() > 2_000 {
        return Err(anyhow!("spend reason must contain 1 to 2000 characters"));
    }
    let task_id = match std::mem::take(&mut request.task_id) {
        FieldPresence::Missing => Some(reason.clone()),
        FieldPresence::Null => None,
        FieldPresence::Value(task_id) => {
            let task_id = task_id.trim().to_string();
            if task_id.is_empty() || task_id.len() > 512 {
                return Err(anyhow!("spend task_id must contain 1 to 512 characters"));
            }
            Some(task_id)
        }
    };
    let account = resolve_agent_account_for_spend(&request, &user, state)?;
    let currency_supplied = request.currency.is_some();
    let currency = normalize_spend_currency(request.currency.as_deref())?;
    let execution_scope = resolve_requested_execution_scope(
        request.execution_scope.as_ref(),
        request.merchant.as_deref(),
    )?;
    let requested_amount = requested_spend_amount(request.amount.as_deref())?;
    let scope_inputs = spend_scope_inputs(
        requested_amount.legacy_cents_ceil(),
        currency,
        currency_supplied,
        request.merchant.as_deref(),
        request.execution_scope.as_ref(),
        execution_scope.as_ref(),
    );
    let account_pub_id = account.pub_id.clone();
    let agent_id = account.agent_id.clone();
    let agent_pub_id = registration_agent_pub_id(&agent_id, state)?;
    log_event(
        "info",
        "spend_request_received",
        json!({
            "operation_key": operation_key,
            "agent_pub_id": agent_pub_id,
            "account_pub_id": account_pub_id,
            "user_id": user.user_id.to_string(),
            "amount": requested_amount,
            "currency": currency.to_string(),
            "merchant": request.merchant.clone(),
            "execution_scope_selector": request.execution_scope.clone(),
            "task_id": task_id.clone(),
            "reason": reason.clone(),
        }),
    );
    let policy = policy_for_spend(state, &user.user_id, &agent_id)?
        .ok_or_else(|| anyhow!("no policy found for current user"))?;

    let outcome = {
        let mut spend_manager = state
            .spend
            .lock()
            .map_err(|_| anyhow!("spend manager lock poisoned"))?;
        let mut budget_manager = state
            .budgets
            .lock()
            .map_err(|_| anyhow!("budget manager lock poisoned"))?;
        let mut governance = state
            .governance
            .lock()
            .map_err(|_| anyhow!("governance store lock poisoned"))?;
        let lease_profile = request.lease_profile.clone().unwrap_or_else(|| {
            spend_manager
                .lease_profile_for_operation(&agent_id, &operation_key)
                .unwrap_or_else(|| state.lease_config.default_lease_profile.clone())
        });
        SpendApprovalService.authorize_selected_at(
            AuthorizeSpendRequest {
                session_id,
                operation_key: operation_key.clone(),
                user: user.clone(),
                agent_id: agent_id.clone(),
                agent_account_id: account.id,
                amount: requested_amount,
                currency,
                merchant: request.merchant.clone(),
                execution_scope,
                task_id,
                reason,
                lease_profile,
            },
            &policy,
            &mut spend_manager,
            &mut budget_manager,
            &mut *governance,
            now,
        )?
    };

    match outcome {
        SpendAuthorizationOutcome::Approved(approval) => {
            log_spend_policy_evaluated(
                &agent_pub_id,
                &agent_id,
                &approval.user.user_id,
                &approval.evaluation,
                true,
            );
            Ok(SpendAuthorization::Authorized(Box::new(AuthorizedSpend {
                account_pub_id,
                agent_pub_id,
                approval,
                scope_inputs,
            })))
        }
        SpendAuthorizationOutcome::Rejected(rejection) => {
            log_spend_policy_evaluated(
                &agent_pub_id,
                &agent_id,
                &rejection.user.user_id,
                &rejection.evaluation,
                false,
            );
            Ok(SpendAuthorization::Response(Box::new(
                spend_rejection_response(rejection, account_pub_id, agent_pub_id, scope_inputs),
            )))
        }
    }
}

fn log_spend_policy_evaluated(
    agent_pub_id: &str,
    agent_id: &AgentId,
    user_id: &UserId,
    evaluation: &hubu_core::spend::SpendEvaluationResponse,
    auth_token_returned: bool,
) {
    log_event(
        "info",
        "spend_policy_evaluated",
        json!({
            "agent_pub_id": agent_pub_id,
            "agent_id": agent_id.to_string(),
            "user_id": user_id.to_string(),
            "decision_id": evaluation.decision_id.to_string(),
            "operation_key": evaluation.operation_key,
            "decision": effect_name(evaluation.evaluation.decision),
            "policy_id": evaluation.evaluation.policy_id,
            "policy_version": evaluation.evaluation.policy_version,
            "auth_token_issued": evaluation.auth_token.is_some(),
            "auth_token_returned": auth_token_returned,
        }),
    );
}

fn spend_rejection_response(
    rejection: RejectedSpendAuthorization,
    account_pub_id: String,
    agent_pub_id: String,
    scope_inputs: SpendScopeInputsHttpResponse,
) -> SpendHttpResponse {
    let policy_decision = policy_decision_response(&rejection.evaluation.evaluation);
    let approval = approval_for_rejected_spend(&rejection, &account_pub_id, &agent_pub_id);
    SpendHttpResponse {
        operation_key: rejection.operation_key,
        task_id: rejection.task_id,
        reason: rejection.reason,
        account_id: account_pub_id,
        agent_id: agent_pub_id,
        decision_id: rejection.evaluation.decision_id.to_string(),
        decision: effect_name(rejection.decision).to_string(),
        reasons: rejection.reasons,
        scope_inputs,
        policy_decision,
        approval,
        auth_token_id: None,
        execution_scope: rejection.execution_scope,
        lease_profile: rejection.lease_profile,
        authorization_expires_at: None,
        budget_hold: None,
        payment: None,
        revision: rejection.evaluation.revision,
        idempotent_replay: rejection.evaluation.idempotent_replay,
        retry_guidance: rejection.evaluation.retry_guidance.clone(),
        attempt_history: rejection.evaluation.attempt_history.clone(),
    }
}

fn normalize_spend_currency(currency: Option<&str>) -> Result<Currency> {
    currency
        .unwrap_or("usd")
        .trim()
        .to_ascii_lowercase()
        .parse::<Currency>()
        .map_err(|error| anyhow!(error))
}

fn spend_scope_inputs(
    amount_minor: i64,
    currency: Currency,
    currency_supplied: bool,
    merchant: Option<&str>,
    selector: Option<&ExecutionScopeSelector>,
    resolved_scope: Option<&ExecutionScope>,
) -> SpendScopeInputsHttpResponse {
    let (provider, executor, capability, billing_merchant) = if let Some(selector) = selector {
        (
            scope_input(
                SpendScopeInputSource::Supplied,
                Some(selector.provider.clone()),
            ),
            scope_input(
                SpendScopeInputSource::Supplied,
                Some(selector.executor.clone()),
            ),
            scope_input(
                SpendScopeInputSource::Supplied,
                Some(selector.capability.clone()),
            ),
            scope_input(
                SpendScopeInputSource::Supplied,
                Some(selector.billing_merchant.clone()),
            ),
        )
    } else if let Some(scope) = resolved_scope {
        (
            scope_input(
                SpendScopeInputSource::Inferred,
                Some(scope.provider.id.clone()),
            ),
            scope_input(
                SpendScopeInputSource::Inferred,
                Some(scope.executor.id.clone()),
            ),
            scope_input(
                SpendScopeInputSource::Inferred,
                Some(scope.capability.id.clone()),
            ),
            scope_input(
                SpendScopeInputSource::Inferred,
                Some(scope.billing_merchant.id.clone()),
            ),
        )
    } else {
        (
            scope_input(SpendScopeInputSource::Omitted, None),
            scope_input(SpendScopeInputSource::Omitted, None),
            scope_input(SpendScopeInputSource::Omitted, None),
            scope_input(SpendScopeInputSource::Omitted, None),
        )
    };
    let target_input = |supplied: Option<&String>, resolved: Option<&String>| {
        supplied
            .map(|value| scope_input(SpendScopeInputSource::Supplied, Some(value.clone())))
            .or_else(|| {
                resolved
                    .map(|value| scope_input(SpendScopeInputSource::Inferred, Some(value.clone())))
            })
    };
    let model = target_input(
        selector.and_then(|selector| selector.model.as_ref()),
        resolved_scope.and_then(|scope| scope.model.as_ref()),
    );
    let image_size = target_input(
        selector.and_then(|selector| selector.image_size.as_ref()),
        resolved_scope.and_then(|scope| scope.image_size.as_ref()),
    );
    SpendScopeInputsHttpResponse {
        amount_minor: scope_input(SpendScopeInputSource::Supplied, Some(amount_minor)),
        currency: scope_input(
            if currency_supplied {
                SpendScopeInputSource::Supplied
            } else {
                SpendScopeInputSource::Inferred
            },
            Some(currency.to_string()),
        ),
        merchant: scope_input(
            if merchant.is_some() {
                SpendScopeInputSource::Supplied
            } else {
                SpendScopeInputSource::Omitted
            },
            merchant.map(str::to_string),
        ),
        provider,
        executor,
        capability,
        billing_merchant,
        model,
        image_size,
    }
}

fn scope_input<T>(
    source: SpendScopeInputSource,
    value: Option<T>,
) -> SpendScopeInputHttpResponse<T> {
    SpendScopeInputHttpResponse { source, value }
}

fn policy_decision_response(
    evaluation: &hubu_core::policy::Evaluation,
) -> PolicyDecisionHttpResponse {
    let decisive = evaluation
        .rule_results
        .iter()
        .filter(|result| {
            if evaluation.decision == Effect::NeedsApproval {
                result.matched && result.configured_effect == Some(Effect::NeedsApproval)
            } else {
                result.matched && result.configured_effect == Some(evaluation.decision)
            }
        })
        .collect::<Vec<_>>();
    let (summary, conditions) =
        if decisive.is_empty() && evaluation.decision == Effect::NeedsApproval {
            let automatic_allow = evaluation
                .rule_results
                .iter()
                .filter(|result| !result.matched && result.configured_effect == Some(Effect::Allow))
                .collect::<Vec<_>>();
            (
                format!(
                    "policy defaulted to needs_approval because no automatic-allow rule matched{}",
                    if automatic_allow.is_empty() {
                        ""
                    } else {
                        "; see the unmet allow conditions"
                    }
                ),
                automatic_allow,
            )
        } else {
            (
                format!(
                    "policy returned {} from {} matching condition{}",
                    effect_name(evaluation.decision),
                    decisive.len(),
                    if decisive.len() == 1 { "" } else { "s" }
                ),
                decisive,
            )
        };
    PolicyDecisionHttpResponse {
        summary,
        decisive_conditions: conditions
            .into_iter()
            .map(|result| PolicyConditionHttpResponse {
                rule_id: result.rule_id.clone(),
                effect: effect_name(result.configured_effect.unwrap_or(evaluation.decision))
                    .to_string(),
                matched: result.matched,
                condition: result
                    .condition
                    .clone()
                    .unwrap_or_else(|| "condition unavailable for legacy decision".to_string()),
            })
            .collect(),
    }
}

fn submit_authorized_payment(
    authorization: &ApprovedSpendAuthorization,
    state: &ServerState,
) -> Result<hubu_core::app::SpendPaymentSettlement> {
    let spend = Arc::clone(&state.spend);
    let mut payment_manager = state
        .payments
        .lock()
        .map_err(|_| anyhow!("payment manager lock poisoned"))?;
    let mut payment_attempts = state
        .payment_attempts
        .lock()
        .map_err(|_| anyhow!("payment attempt store lock poisoned"))?;
    let mut budget_manager = state
        .budgets
        .lock()
        .map_err(|_| anyhow!("budget manager lock poisoned"))?;
    let mut governance = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?;

    Ok(SpendApprovalService.submit_payment(
        authorization,
        SpendPaymentSpec {
            idempotency_key: format!(
                "{}:{}",
                authorization.evaluation.decision_id,
                authorization.task_id.as_deref().unwrap_or_default()
            ),
            rail: PaymentRailKind::FiatMock,
            destination: PaymentDestination::FiatAccount {
                account_ref: "local-merchant-account".to_string(),
            },
            memo: Some("Hubu mock payment".to_string()),
            failed_payment_hold_policy: FailedPaymentHoldPolicy::Release,
        },
        &mut payment_manager,
        &mut *payment_attempts,
        &mut budget_manager,
        &mut *governance,
        move |token_id| {
            spend
                .lock()
                .map_err(|_| SpendApprovalError::UsedSpendAuthTokenMissing)?
                .auth_token_record(token_id)
                .ok_or(SpendApprovalError::UsedSpendAuthTokenMissing)
        },
    )?)
}

fn policy_for_spend(
    state: &ServerState,
    user_id: &UserId,
    agent_id: &AgentId,
) -> Result<Option<hubu_core::persistence::SelectedSpendPolicy>> {
    let policies = state
        .policies
        .lock()
        .map_err(|_| anyhow!("policy store lock poisoned"))?;
    Ok(policies
        .get(&(
            user_id.clone(),
            PolicyAssignmentScope::AgentOverride(agent_id.clone()),
        ))
        .or_else(|| policies.get(&(user_id.clone(), PolicyAssignmentScope::UserDefault)))
        .cloned())
}

fn reconcile_expired_budget_holds(state: &ServerState) -> Result<()> {
    reconcile_expired_budget_holds_at(state, Utc::now())
}

fn reconcile_expired_budget_holds_at(state: &ServerState, now: DateTime<Utc>) -> Result<()> {
    let mut budgets = state
        .budgets
        .lock()
        .map_err(|_| anyhow!("budget manager lock poisoned"))?;
    let mut governance = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance store lock poisoned"))?;
    governance.expire_overdue_budget_holds(now)?;
    budgets.expire_overdue_budget_holds(now)?;
    Ok(())
}

fn resolve_agent_account_for_spend(
    request: &SpendHttpRequest,
    user: &UserContext,
    state: &ServerState,
) -> Result<AgentAccount> {
    if request.agent_id.is_some() {
        return Err(anyhow!(
            "spend request must include account_id; agent_id is no longer accepted for spend"
        ));
    }

    let registration = state
        .registration
        .lock()
        .map_err(|_| anyhow!("registration manager lock poisoned"))?;

    let account_pub_id = request
        .account_id
        .as_deref()
        .ok_or_else(|| anyhow!("spend request must include account_id"))?;
    let account = registration
        .account_for_pub_id(account_pub_id)?
        .ok_or_else(|| anyhow!("unknown public account id {account_pub_id}"))?;

    if account.owner_user_id != user.user_id {
        return Err(anyhow!(
            "account {} is not owned by resolved user",
            account.pub_id
        ));
    }

    if account.account_status != AccountStatus::Active {
        return Err(anyhow!("account {} is not active", account.pub_id));
    }

    Ok(account)
}

fn registration_agent_pub_id(agent_id: &AgentId, state: &ServerState) -> Result<String> {
    let registration = state
        .registration
        .lock()
        .map_err(|_| anyhow!("registration manager lock poisoned"))?;
    registration
        .agent_for_id(agent_id)?
        .map(|agent| agent.pub_id)
        .ok_or_else(|| anyhow!("agent index is stale for account owner"))
}

fn budget_hold_response(update: BudgetHoldUpdate) -> BudgetHoldHttpResponse {
    match update {
        BudgetHoldUpdate::Settled(response) => BudgetHoldHttpResponse {
            hold_id: response.hold.id.to_string(),
            budget_id: public_budget_id(&response.hold.budget_id),
            status: "settled".to_string(),
            amount: MoneyHttpResponse::new(response.hold.amount, response.hold.currency),
            consumed_amount: MoneyHttpResponse::new(
                response.balance.consumed_amount,
                response.hold.currency,
            ),
            frozen_amount: MoneyHttpResponse::new(
                response.balance.frozen_amount,
                response.hold.currency,
            ),
            remaining_amount: MoneyHttpResponse::new(
                response.balance.remaining_amount,
                response.hold.currency,
            ),
        },
        BudgetHoldUpdate::Released(response) => BudgetHoldHttpResponse {
            hold_id: response.hold.id.to_string(),
            budget_id: public_budget_id(&response.hold.budget_id),
            status: "released".to_string(),
            amount: MoneyHttpResponse::new(response.hold.amount, response.hold.currency),
            consumed_amount: MoneyHttpResponse::new(
                response.balance.consumed_amount,
                response.hold.currency,
            ),
            frozen_amount: MoneyHttpResponse::new(
                response.balance.frozen_amount,
                response.hold.currency,
            ),
            remaining_amount: MoneyHttpResponse::new(
                response.balance.remaining_amount,
                response.hold.currency,
            ),
        },
        BudgetHoldUpdate::Frozen(response) => frozen_budget_hold_response(response),
    }
}

fn frozen_budget_hold_response(response: ReserveBudgetResponse) -> BudgetHoldHttpResponse {
    BudgetHoldHttpResponse {
        hold_id: response.hold.id.to_string(),
        budget_id: public_budget_id(&response.hold.budget_id),
        status: "frozen".to_string(),
        amount: MoneyHttpResponse::new(response.hold.amount, response.hold.currency),
        consumed_amount: MoneyHttpResponse::new(
            response.balance.consumed_amount,
            response.hold.currency,
        ),
        frozen_amount: MoneyHttpResponse::new(
            response.balance.frozen_amount,
            response.hold.currency,
        ),
        remaining_amount: MoneyHttpResponse::new(
            response.balance.remaining_amount,
            response.hold.currency,
        ),
    }
}

fn budget_hold_state_response(
    hold: BudgetHold,
    balance: hubu_core::budget::BudgetBalance,
) -> BudgetHoldHttpResponse {
    BudgetHoldHttpResponse {
        hold_id: hold.id.to_string(),
        budget_id: public_budget_id(&hold.budget_id),
        status: budget_hold_status_name(&hold.status).to_string(),
        amount: MoneyHttpResponse::new(hold.amount, hold.currency),
        consumed_amount: MoneyHttpResponse::new(balance.consumed_amount, hold.currency),
        frozen_amount: MoneyHttpResponse::new(balance.frozen_amount, hold.currency),
        remaining_amount: MoneyHttpResponse::new(balance.remaining_amount, hold.currency),
    }
}

fn budget_response(budget: BudgetWithBalance, state: &ServerState) -> Result<BudgetHttpResponse> {
    budget_response_at(budget, state, Utc::now())
}

fn budget_response_at(
    budget: BudgetWithBalance,
    state: &ServerState,
    now: DateTime<Utc>,
) -> Result<BudgetHttpResponse> {
    evaluated_budget_response(budget.evaluate_at(now)?, state)
}

fn evaluated_budget_response(
    budget: EvaluatedBudget,
    state: &ServerState,
) -> Result<BudgetHttpResponse> {
    let current = budget.current;
    Ok(BudgetHttpResponse {
        budget_id: public_budget_id(&current.budget.id),
        agent_id: registration_agent_pub_id(&current.budget.agent_id, state)?,
        current_version_id: public_budget_version_id(&current.version.id),
        current_revision: current.version.revision,
        amount_limit: MoneyHttpResponse::new(current.version.amount_limit, current.budget.currency),

        currency: current.budget.currency.to_string(),
        starting_at: current.budget.period.starting_at.to_rfc3339(),
        ending_before: current
            .budget
            .period
            .ending_before
            .map(|ending_before| ending_before.to_rfc3339()),
        status: budget.availability.as_str().to_string(),
        consumed_amount: MoneyHttpResponse::new(
            current.balance.consumed_amount,
            current.budget.currency,
        ),
        frozen_amount: MoneyHttpResponse::new(
            current.balance.frozen_amount,
            current.budget.currency,
        ),
        remaining_amount: MoneyHttpResponse::new(
            current.balance.remaining_amount,
            current.budget.currency,
        ),
    })
}

fn budget_version_http_response(
    version: BudgetVersion,
    predecessor_revision: Option<u64>,
    currency: Currency,
) -> BudgetVersionHttpResponse {
    debug_assert_eq!(
        version.predecessor_version_id.is_some(),
        predecessor_revision.is_some()
    );
    BudgetVersionHttpResponse {
        version_id: public_budget_version_id(&version.id),
        revision: version.revision,
        predecessor_version_id: version
            .predecessor_version_id
            .as_ref()
            .map(public_budget_version_id),
        predecessor_revision,
        amount_limit: MoneyHttpResponse::new(version.amount_limit, currency),

        effective_at: version.effective_at.to_rfc3339(),
        actor: public_budget_version_actor(version.actor),
        source: version.source,
        reason: version.reason,
        request_fingerprint: version.request_fingerprint,
        created_at: version.created_at.to_rfc3339(),
    }
}

fn public_budget_version_actor(actor: String) -> String {
    actor
        .parse::<UserId>()
        .map(|user_id| format!("usr_{}", user_id.public_suffix()))
        .unwrap_or(actor)
}

fn spending_target_response(
    target: SpendingTarget,
    state: &ServerState,
) -> Result<SpendingTargetHttpResponse> {
    let allocated = max_concurrent_allocated_amount(
        &budgets_for_user_id(&target.owner_user_id, state)?,
        &target,
    );
    let exceeded_by = spending_target_excess(allocated, target.target_amount);
    Ok(SpendingTargetHttpResponse {
        target_id: public_spending_target_id(&target.id),
        target_amount: MoneyHttpResponse::new(target.target_amount, target.currency),
        allocated_amount: MoneyHttpResponse::new(allocated, target.currency),
        exceeded_by: MoneyHttpResponse::new(exceeded_by, target.currency),

        is_exceeded: exceeded_by > Amount::ZERO,
        currency: target.currency.to_string(),
        starting_at: target.period.starting_at.to_rfc3339(),
        ending_before: target
            .period
            .ending_before
            .map(|ending_before| ending_before.to_rfc3339()),
        status: spending_target_status_name(&target).to_string(),
    })
}

fn spending_target_warnings_for_periods(
    user: &UserContext,
    periods: &[TimePeriod],
    currency: Currency,
    state: &ServerState,
) -> Result<Vec<SpendingTargetWarningHttpResponse>> {
    let targets = {
        let manager = state
            .spending_targets
            .lock()
            .map_err(|_| anyhow!("spending target manager lock poisoned"))?;
        manager.get_targets_by_user_id(&user.user_id)
    };
    let budgets = budgets_for_user(user, &ReadScope::Owner, state)?;
    Ok(targets
        .into_iter()
        .filter(|target| {
            target.status == SpendingTargetStatus::Active
                && target.currency == currency
                && periods
                    .iter()
                    .any(|period| periods_overlap(&target.period, period))
        })
        .filter_map(|target| {
            let allocated = max_concurrent_allocated_amount(&budgets, &target);
            let exceeded_by = spending_target_excess(allocated, target.target_amount);
            (exceeded_by > Amount::ZERO).then(|| SpendingTargetWarningHttpResponse {
                target_id: public_spending_target_id(&target.id),
                target_amount: MoneyHttpResponse::new(target.target_amount, target.currency),
                allocated_amount: MoneyHttpResponse::new(allocated, target.currency),
                exceeded_by: MoneyHttpResponse::new(exceeded_by, target.currency),



                message: format!(
                    "agent budget allocations exceed the advisory spending target by {} {}; the budget change was not blocked",
                    target.currency.to_string().to_ascii_uppercase(),
                    exceeded_by.display()
                ),
            })
        })
        .collect())
}

fn budgets_for_user_id(user_id: &UserId, state: &ServerState) -> Result<Vec<BudgetWithBalance>> {
    budgets_for_user(&UserContext::new(user_id.clone()), &ReadScope::Owner, state)
}

fn max_concurrent_allocated_amount(
    budgets: &[BudgetWithBalance],
    target: &SpendingTarget,
) -> Amount {
    let mut changes = BTreeMap::<DateTime<Utc>, i128>::new();
    for budget in budgets.iter().filter(|budget| {
        budget.budget.currency == target.currency
            && budget.budget.administrative_state != BudgetAdministrativeState::Revoked
            && periods_overlap(&budget.budget.period, &target.period)
    }) {
        let starting_at = budget
            .budget
            .period
            .starting_at
            .max(target.period.starting_at);
        let ending_before = match (
            budget.budget.period.ending_before,
            target.period.ending_before,
        ) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        };
        if ending_before.is_some_and(|ending_before| ending_before <= starting_at) {
            continue;
        }
        let limit = i128::from(budget.version.amount_limit.units());
        *changes.entry(starting_at).or_default() += limit;
        if let Some(ending_before) = ending_before {
            *changes.entry(ending_before).or_default() -= limit;
        }
    }

    let mut allocated = 0_i128;
    let mut maximum = 0_i128;
    for change in changes.values() {
        allocated += change;
        maximum = maximum.max(allocated);
    }
    Amount::from_units(i64::try_from(maximum).unwrap_or(i64::MAX))
}

/// How far concurrent allocations exceed an advisory target (never negative).
fn spending_target_excess(allocated: Amount, target: Amount) -> Amount {
    allocated
        .checked_sub(target)
        .unwrap_or(Amount::from_units(i64::MAX))
        .max(Amount::ZERO)
}

fn spending_target_status_name(target: &SpendingTarget) -> &'static str {
    if target.status == SpendingTargetStatus::Revoked {
        "revoked"
    } else if target
        .period
        .ending_before
        .is_some_and(|ending_before| ending_before <= Utc::now())
    {
        "expired"
    } else if target.period.starting_at > Utc::now() {
        "scheduled"
    } else {
        "active"
    }
}

fn public_budget_id(budget_id: &BudgetId) -> String {
    format!("bgt_{}", budget_id.public_suffix())
}

fn public_budget_version_id(version_id: &BudgetVersionId) -> String {
    format!("bgv_{}", version_id.public_suffix())
}

fn public_spending_target_id(target_id: &SpendingTargetId) -> String {
    format!("tgt_{}", target_id.public_suffix())
}

fn required_budget_agent_id(
    agent_pub_id: Option<&str>,
    user: &UserContext,
    state: &ServerState,
) -> Result<AgentId> {
    match agent_pub_id {
        Some(agent_pub_id) => resolve_agent_id_for_user(agent_pub_id, user, state),
        None => Err(anyhow!("budget create requires --agent-id")),
    }
}

fn budget_hold_status_name(status: &BudgetHoldStatus) -> &'static str {
    match status {
        BudgetHoldStatus::Frozen => "frozen",
        BudgetHoldStatus::Claimed => "claimed",
        BudgetHoldStatus::Settled => "settled",
        BudgetHoldStatus::Released => "released",
        BudgetHoldStatus::Expired => "expired",
    }
}

fn parse_optional_datetime(value: Option<String>) -> Result<Option<DateTime<Utc>>> {
    value
        .map(|value| {
            DateTime::parse_from_rfc3339(&value)
                .map(|parsed| parsed.with_timezone(&Utc))
                .with_context(|| format!("parse datetime `{value}`"))
        })
        .transpose()
}

fn resolve_agent_id_for_user(
    agent_pub_id: &str,
    user: &UserContext,
    state: &ServerState,
) -> Result<AgentId> {
    let registration = state
        .registration
        .lock()
        .map_err(|_| anyhow!("registration manager lock poisoned"))?;
    let agent_id = registration
        .agent_id_for_pub_id(agent_pub_id)?
        .ok_or_else(|| unknown_public_agent(agent_pub_id))?;
    let agent = registration
        .agent_for_id(&agent_id)?
        .ok_or_else(|| anyhow!("agent index is stale for {agent_pub_id}"))?;
    if agent.owner_user_id != user.user_id {
        return Err(anyhow!(
            "agent {agent_pub_id} is not owned by resolved user"
        ));
    }
    Ok(agent_id)
}

#[derive(Debug, thiserror::Error)]
#[error("unknown public agent id {0}")]
struct UnknownPublicAgent(String);

fn unknown_public_agent(agent_pub_id: &str) -> anyhow::Error {
    UnknownPublicAgent(agent_pub_id.to_owned()).into()
}

fn authenticated_user_context(state: &ServerState) -> Result<UserContext> {
    Ok(UserContext::new(state.auth.owner_user_id()?))
}

fn authenticated_user(state: &ServerState) -> Result<User> {
    let owner_user_id = state.auth.owner_user_id()?;
    let users = state
        .users
        .lock()
        .map_err(|_| anyhow!("user manager lock poisoned"))?;
    users
        .user_for_id(&owner_user_id)?
        .ok_or_else(|| anyhow!("authenticated local API owner is missing"))
}

fn owner_metadata_for_user_id(user_id: &UserId, state: &ServerState) -> Result<OwnerHttpMetadata> {
    let users = state
        .users
        .lock()
        .map_err(|_| anyhow!("user manager lock poisoned"))?;
    let user = users
        .user_for_id(user_id)?
        .ok_or_else(|| anyhow!("unknown owner user {user_id}"))?;

    Ok(OwnerHttpMetadata {
        pub_id: user.pub_id,
        username: user.username,
        display_name: user.display_name,
    })
}

fn list_ledger(state: &ServerState, scope: &ReadScope) -> Result<LedgerHttpResponse> {
    let user = scope.user_context(state)?;
    let payments = state
        .payments
        .lock()
        .map_err(|_| anyhow!("payment manager lock poisoned"))?;
    let ledger = payments.ledger();
    let transactions = match scope {
        ReadScope::Owner => ledger.list_transactions()?,
        ReadScope::Account {
            agent_id,
            account_id,
            ..
        } => ledger.wallet_transactions_for_account(&user.user_id, agent_id, account_id)?,
    };
    let transactions = transactions
        .into_iter()
        .filter(|transaction| transaction.owner_user_id == user.user_id)
        .map(|transaction| ledger_transaction_response(payments.ledger(), transaction, state))
        .collect::<Result<Vec<_>>>()?;

    Ok(LedgerHttpResponse { transactions })
}

fn ledger_transaction_response(
    ledger: &SqliteLedger,
    transaction: LedgerTransaction,
    state: &ServerState,
) -> Result<LedgerTransactionHttpResponse> {
    let transaction_owner = owner_metadata_for_user_id(&transaction.owner_user_id, state)?;
    let entries = ledger
        .entries_for_transaction(&transaction.id)?
        .into_iter()
        .map(|entry| {
            let entry_owner = owner_metadata_for_user_id(&entry.owner_user_id, state)?;
            Ok(LedgerEntryHttpResponse {
                id: entry.id.to_string(),
                owner_user_id: entry_owner.pub_id,
                owner_user_name: entry_owner.display_name,
                account_id: entry.account_id.to_string(),
                direction: match entry.direction {
                    hubu_wallet::LedgerDirection::Debit => "debit",
                    hubu_wallet::LedgerDirection::Credit => "credit",
                }
                .to_string(),

                amount: MoneyHttpResponse::new(
                    Amount::from_legacy_cents(entry.amount_cents)?,
                    entry.currency,
                ),
                currency: entry.currency.to_string(),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(LedgerTransactionHttpResponse {
        id: transaction.id.to_string(),
        owner_user_id: transaction_owner.pub_id,
        owner_user_name: transaction_owner.display_name,
        external_ref: transaction.external_ref,
        description: transaction.description,
        created_at: transaction.created_at.to_rfc3339(),
        entries,
    })
}

fn effect_name(effect: Effect) -> &'static str {
    match effect {
        Effect::Allow => "allow",
        Effect::Deny => "deny",
        Effect::NeedsApproval => "needs_approval",
    }
}

fn payment_status_name(status: PaymentStatus) -> &'static str {
    match status {
        PaymentStatus::Succeeded => "succeeded",
        PaymentStatus::Failed => "failed",
    }
}

fn to_json<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("HTTP response should serialize")
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: String,
}

struct HttpResponse {
    status: u16,
    body: Value,
}

struct OwnerHttpMetadata {
    pub_id: String,
    username: Option<String>,
    display_name: String,
}

fn parse_request(raw: &str) -> Result<HttpRequest> {
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("invalid HTTP request"))?;
    let mut request_line = head
        .split("\r\n")
        .next()
        .unwrap_or_default()
        .split_whitespace();
    let method = request_line
        .next()
        .ok_or_else(|| anyhow!("missing method"))?
        .to_string();
    let target = request_line.next().ok_or_else(|| anyhow!("missing path"))?;
    let version = request_line
        .next()
        .ok_or_else(|| anyhow!("missing HTTP version"))?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(anyhow!("unsupported HTTP version"));
    }
    if request_line.next().is_some() {
        return Err(anyhow!("malformed HTTP request line"));
    }
    let (path, query) = split_path_and_query(target);
    let governance_path = governance::is_read_path(&path);
    let mut invalid_governance_query = false;
    if matches!(
        path.as_str(),
        "/ledger/transactions"
            | "/ledger/summary"
            | "/spend/authorizations"
            | "/spend/authorizations/show"
    ) || governance_path
    {
        let mut keys = std::collections::HashSet::new();
        for pair in target
            .split_once('?')
            .map(|(_, q)| q)
            .unwrap_or("")
            .split('&')
            .filter(|p| !p.is_empty())
        {
            let key = match history::decode(pair.split_once('=').map(|(k, _)| k).unwrap_or(pair)) {
                Ok(key) => key,
                Err(_) if governance_path => {
                    invalid_governance_query = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if !keys.insert(key) {
                if governance_path {
                    invalid_governance_query = true;
                    continue;
                }
                return Err(anyhow!("duplicate read query parameter"));
            }
        }
    }
    let mut headers = HashMap::new();
    for line in head.split("\r\n").skip(1) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| anyhow!("malformed HTTP header"))?;
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Err(anyhow!("empty HTTP header name"));
        }
        if headers.insert(name, value.trim().to_string()).is_some() {
            return Err(anyhow!("duplicate HTTP header"));
        }
    }

    let request = HttpRequest {
        method,
        path,
        query,
        headers,
        body: body.to_string(),
    };
    if invalid_governance_query {
        return Err(governance::InvalidQueryRequest { request }.into());
    }
    Ok(request)
}

fn split_path_and_query(target: &str) -> (String, HashMap<String, String>) {
    let Some((path, query_text)) = target.split_once('?') else {
        return (target.to_string(), HashMap::new());
    };
    let query = query_text
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key.to_string(), value.to_string())
        })
        .collect();
    (path.to_string(), query)
}

fn query_flag(request: &HttpRequest, name: &str) -> bool {
    request
        .query
        .get(name)
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes"))
}

fn write_response(stream: &mut impl Write, response: HttpResponse) -> Result<()> {
    let body = response.body.to_string();
    let status_text = match response.status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Content",
        500 => "Internal Server Error",
        _ => "Bad Request",
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.status,
        status_text,
        body.len(),
        body
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    fn test_amount_units(value: &Value) -> i64 {
        let units = value["units"].as_str().unwrap().parse::<i64>().unwrap();
        let scale = value["scale"].as_u64().unwrap();
        assert!(scale <= 6);
        units * 10_i64.pow(6 - scale as u32)
    }
    impl MoneyHttpResponse {
        fn whole_cents(&self) -> i64 {
            let units = self.units.parse::<i64>().unwrap();
            assert_eq!(units % 10000, 0, "whole-cent fixture must stay exact");
            units / 10000
        }
    }
    mod authorization_void;
    mod credential_routes;
    mod governance;
    mod history;
    mod owner_presence_routes;
    mod read_scope;
    use super::*;
    use chrono::Duration;

    #[cfg(unix)]
    #[test]
    fn generated_credentials_publish_atomically_and_reject_partial_state() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let root = tempdir().unwrap();
        let credential = root.path().join("auth");
        let token = create_token_file(&credential, "hubu_", true).unwrap();
        assert!(token
            .strip_prefix("hubu_")
            .is_some_and(|suffix| suffix.parse::<AgentSessionId>().is_ok()));
        assert_eq!(
            fs::metadata(&credential).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(fs::read_dir(root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));

        for (name, prefix, contents) in [
            ("truncated-auth", "hubu_", "hubu"),
            ("empty-auth-suffix", "hubu_", "hubu_"),
            ("truncated-approval", "hubu_approve_", "hubu_approve"),
            (
                "truncated-reconciliation",
                "hubu_reconcile_",
                "hubu_reconcile",
            ),
        ] {
            let partial = root.path().join(name);
            fs::write(&partial, format!("{contents}\n")).unwrap();
            fs::set_permissions(&partial, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(create_token_file(&partial, prefix, true)
                .unwrap_err()
                .to_string()
                .contains("incomplete generated credential state"));
        }

        let tampered = root.path().join("tampered-managed");
        fs::write(&tampered, b"arbitrary-capability\n").unwrap();
        fs::set_permissions(&tampered, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(create_token_file(&tampered, "hubu_", true)
            .unwrap_err()
            .to_string()
            .contains("incomplete generated credential state"));

        let external = root.path().join("operator-supplied");
        fs::write(&external, b"hubu_custom_secret\n").unwrap();
        fs::set_permissions(&external, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            create_token_file(&external, "hubu_", false).unwrap(),
            "hubu_custom_secret"
        );

        let missing_external = root.path().join("missing-operator-supplied");
        assert!(create_token_file(&missing_external, "hubu_", false)
            .unwrap_err()
            .to_string()
            .contains("externally supplied and does not exist"));
        assert!(!missing_external.exists());

        assert!(!credential_file_is_generated_state(Some(&external), None));
        assert!(credential_file_is_generated_state(
            Some(&missing_external),
            None
        ));
        assert!(credential_file_is_generated_state(
            Some(&external),
            Some("1")
        ));
        assert!(!credential_file_is_generated_state(
            Some(&missing_external),
            Some("0")
        ));
    }

    #[test]
    fn parses_lease_config_yaml() {
        let config = parse_lease_config(
            r#"
authorization_ttl_seconds: 600
default_lease_profile: batch
lease_profiles:
  batch:
    claim_ttl_seconds: 1800
"#,
            "test-lease.yaml",
        )
        .expect("lease YAML should parse");

        assert_eq!(config.authorization_ttl_seconds, 600);
        assert_eq!(config.default_lease_profile, "batch");
        let batch = config.lease_profiles.get("batch").expect("batch profile");
        assert_eq!(batch.claim_ttl_seconds, 1800);
    }

    #[test]
    fn lease_config_yaml_rejects_unknown_fields() {
        let error = parse_lease_config(
            r#"
authorization_ttl_seconds: 600
default_lease_profile: batch
lease_profiles:
  batch:
    claim_ttl_seconds: 1800
    retry_seconds: 10
"#,
            "test-lease.yaml",
        )
        .expect_err("unknown lease fields should fail");

        assert!(error
            .to_string()
            .contains("parse lease config `test-lease.yaml`"));
    }

    #[test]
    fn lease_config_yaml_rejects_missing_fields_and_malformed_yaml() {
        for yaml in [
            "authorization_ttl_seconds: 600\ndefault_lease_profile: batch\nlease_profiles:\n  batch: {}\n",
            "authorization_ttl_seconds: 600\ndefault_lease_profile: [batch\nlease_profiles: {}\n",
        ] {
            let error = parse_lease_config(yaml, "test-lease.yaml")
                .expect_err("invalid lease YAML should fail");
            assert!(error
                .to_string()
                .contains("parse lease config `test-lease.yaml`"));
        }
    }

    fn read_test_request(reader: &mut impl Read) -> Result<String> {
        read_http_request_with_guard(reader, |_| Ok(()))
    }

    #[test]
    fn reads_exact_declared_body_without_waiting_for_eof() {
        let request =
            b"POST /init HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}trailing";
        let raw = read_test_request(&mut request.as_slice()).expect("request should be framed");

        assert_eq!(
            raw,
            "POST /init HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}"
        );
        assert_eq!(
            parse_request(&raw).expect("request should parse").body,
            "{}"
        );
    }

    #[test]
    fn preserves_body_bytes_read_with_the_headers() {
        let first = b"POST /init HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{";
        let second = b"}";
        let mut request = first.as_slice().chain(second.as_slice());

        let raw = read_test_request(&mut request).expect("chunked request should be framed");

        assert_eq!(
            parse_request(&raw).expect("request should parse").body,
            "{}"
        );
    }

    #[test]
    fn checks_the_absolute_deadline_before_every_read() {
        struct OneByteReader<'a>(&'a [u8]);

        impl Read for OneByteReader<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_empty() || buffer.is_empty() {
                    return Ok(0);
                }
                buffer[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }

        let mut request = OneByteReader(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let mut reads_allowed = 3;
        let error = read_http_request_with_guard(&mut request, |_| {
            if reads_allowed == 0 {
                return Err(anyhow!("HTTP request read deadline exceeded"));
            }
            reads_allowed -= 1;
            Ok(())
        })
        .expect_err("slow-drip request should exceed the absolute deadline");

        assert_eq!(error.to_string(), "HTTP request read deadline exceeded");
    }

    #[test]
    fn standard_client_receives_response_without_half_close() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener should bind");
        let address = listener
            .local_addr()
            .expect("listener should have an address");
        let path =
            std::env::temp_dir().join(format!("hubu-api-standard-client-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("server should accept client");
            handle_connection(stream, &state)
        });

        let mut client = TcpStream::connect(address).expect("client should connect");
        client
            .set_read_timeout(Some(StdDuration::from_secs(2)))
            .expect("client timeout should be set");
        client
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("client should send request");
        let mut response = String::new();
        let read_result = client.read_to_string(&mut response);
        drop(client);

        server
            .join()
            .expect("server thread should finish")
            .expect("server should handle request");
        read_result.expect("client should receive response without closing its write side");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with("{\"status\":\"ok\"}"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn rejects_incomplete_malformed_and_oversized_requests() {
        let incomplete = b"GET /health HTTP/1.1\r\nHost: localhost\r\n";
        assert!(read_test_request(&mut incomplete.as_slice()).is_err());

        let incomplete_body =
            b"POST /init HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{";
        assert!(read_test_request(&mut incomplete_body.as_slice()).is_err());

        let malformed_length =
            b"POST /init HTTP/1.1\r\nHost: localhost\r\nContent-Length: nope\r\n\r\n";
        assert!(read_test_request(&mut malformed_length.as_slice()).is_err());

        let unsupported_transfer_encoding =
            b"POST /init HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(read_test_request(&mut unsupported_transfer_encoding.as_slice()).is_err());

        let oversized_body = format!(
            "POST /init HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            MAX_HTTP_BODY_BYTES + 1
        );
        assert!(read_test_request(&mut oversized_body.as_bytes()).is_err());

        let mut oversized_headers = b"GET /health HTTP/1.1\r\nX-Large: ".to_vec();
        oversized_headers.resize(oversized_headers.len() + MAX_HTTP_HEADER_BYTES, b'a');
        assert!(read_test_request(&mut oversized_headers.as_slice()).is_err());

        let malformed_header = "GET /health HTTP/1.1\r\nnot-a-header\r\n\r\n";
        assert!(parse_request(malformed_header).is_err());
    }

    fn settlement_receipt_json(actual_vendor_cost_cents: i64) -> Value {
        json!({
            "actual_vendor_cost_cents": actual_vendor_cost_cents,
            "provider_request_id": "provider-request-123",
            "price_model_snapshot": {
                "provider": "example-image-provider",
                "model": "image-model-v1",
                "unit_price_cents": actual_vendor_cost_cents,
                "pricing_unit": "image",
                "currency": "usd",
            },
            "artifact_reference": "artifact://hubu-logo.png",
        })
    }

    fn precise_settlement_receipt_json(amount: i64, scale: u32) -> Value {
        json!({
            "actual_vendor_cost": {
                "amount": amount,
                "scale": scale,
                "currency": "USD"
            },
            "provider_request_id": "provider-request-precise",
            "price_model_snapshot": {
                "provider": "example-image-provider",
                "model": "image-model-v1",
                "quoted_amount": amount,
                "quoted_scale": scale,
                "pricing_unit": "image",
                "currency": "USD",
                "frozen_pricing_revision": "2026-08-28"
            },
            "artifact_reference": "artifact://hubu-logo.png",
        })
    }

    fn public_request(method: &str, path: &str) -> HttpRequest {
        let (path, query) = split_path_and_query(path);
        HttpRequest {
            method: method.to_string(),
            path,
            query,
            headers: HashMap::new(),
            body: String::new(),
        }
    }

    fn with_test_authority(mut request: HttpRequest) -> HttpRequest {
        if effective_route_access(&request) == RouteAccess::Executor {
            request.headers.insert(
                "authorization".into(),
                format!(
                    "Hubu-Executor {}",
                    TEST_BOOTSTRAP.1.executor_token().as_str()
                ),
            );
        }
        request
    }

    fn authenticated_json_request(path: &str, body: Value) -> HttpRequest {
        let (path, query) = split_path_and_query(path);
        let mut headers = HashMap::new();
        headers.insert("host".to_string(), "127.0.0.1:8787".to_string());
        headers.insert("content-type".to_string(), "application/json".to_string());
        headers.insert(
            "authorization".to_string(),
            format!("Bearer {TEST_AUTH_TOKEN}"),
        );
        with_test_authority(HttpRequest {
            method: "POST".to_string(),
            path,
            query,
            headers,
            body: body.to_string(),
        })
    }

    fn approval_json_request(body: Value) -> HttpRequest {
        let mut request = authenticated_json_request("/spend/approval/resolve", body);
        request.headers.insert(
            APPROVAL_CAPABILITY_HEADER.to_string(),
            TEST_APPROVAL_TOKEN.to_string(),
        );
        request
    }

    fn authenticated_get_request(path: &str) -> HttpRequest {
        let (path, query) = split_path_and_query(path);
        let mut headers = HashMap::new();
        headers.insert("host".to_string(), "127.0.0.1:8787".to_string());
        headers.insert(
            "authorization".to_string(),
            format!("Bearer {TEST_AUTH_TOKEN}"),
        );
        with_test_authority(HttpRequest {
            method: "GET".to_string(),
            path,
            query,
            headers,
            body: String::new(),
        })
    }

    fn set_test_spending_target(
        state: &ServerState,
        amount_cents: i64,
    ) -> SpendingTargetHttpResponse {
        set_spending_target(
            json!({
                "amount": Amount::from_legacy_cents(amount_cents).unwrap().display(),
            })
            .to_string(),
            state,
        )
        .expect("spending target should be set")
        .target
    }

    fn create_test_agent_budget(
        state: &ServerState,
        agent_pub_id: &str,
        amount_cents: i64,
    ) -> CreateBudgetHttpResponse {
        create_budget(
            json!({
                "agent_id": agent_pub_id,
                "amount": Amount::from_legacy_cents(amount_cents).unwrap().display(),
            })
            .to_string(),
            state,
        )
        .expect("agent budget should be created")
    }

    fn rename_http_request(body: Value) -> HttpRequest {
        let mut request = authenticated_json_request("/agents/rename", body);
        request.headers.insert(
            APPROVAL_CAPABILITY_HEADER.to_string(),
            TEST_APPROVAL_TOKEN.to_string(),
        );
        request
    }

    fn rename_test_state(label: &str) -> (std::path::PathBuf, ServerState, InitHttpResponse) {
        let path = std::env::temp_dir().join(format!("hubu-api-{label}-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "username": "alice-example",
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create user");
        (path, state, user)
    }

    fn register_named(state: &ServerState, user: &InitHttpResponse, name: &str) -> Result<Value> {
        let envelope = simple_registration_envelope(name, "dev", &user.user_id);
        register_agent(serde_json::to_string(&envelope)?, state).map(to_json)
    }

    fn rename_via_route(state: &ServerState, agent_id: &str, name: &str) -> HttpResponse {
        route(
            rename_http_request(json!({
                "agent_id": agent_id,
                "name": name,
                "reason": "fix typo",
            })),
            state,
        )
    }

    #[test]
    fn owner_rename_preserves_agent_account_budgets_policies_and_ledger() {
        let (path, state, user) = rename_test_state("rename-preserves");
        let registered = register_named(&state, &user, "reserch-agent").unwrap();
        let agent_id = registered["agent_id"].as_str().unwrap().to_string();
        let account_id = registered["account_id"].as_str().unwrap().to_string();
        add_policy(
            json!({ "agent_id": agent_id, "daily_limit": "50.00" }).to_string(),
            &state,
        )
        .expect("agent policy should attach");
        create_test_agent_budget(&state, &agent_id, 10_000);
        spend(
            json!({
                "operation_key": "before-rename",
                "account_id": account_id,
                "amount": "10.00",
                "reason": "test purchase",
                "merchant": "Acme Cafe",
            })
            .to_string(),
            &state,
        )
        .expect("spend before rename should pay");
        let snapshot = |state: &ServerState| {
            ["/budgets", "/policies", "/ledger"].map(|path| {
                let response = route(authenticated_get_request(path), state);
                assert_eq!(response.status, 200, "{path}");
                response.body
            })
        };
        let before = snapshot(&state);

        let renamed = rename_via_route(&state, &agent_id, "research-agent");
        assert_eq!(renamed.status, 200, "{}", renamed.body);
        assert_eq!(renamed.body["agent_id"], agent_id);
        assert_eq!(renamed.body["account_id"], account_id);
        assert_eq!(renamed.body["display_name"], "research-agent");
        assert_eq!(renamed.body["previous_display_name"], "reserch-agent");
        assert_eq!(renamed.body["revision"]["revision"], 1);

        assert_eq!(snapshot(&state), before);
        let agents = route(authenticated_get_request("/agents"), &state).body;
        assert_eq!(agents["agents"].as_array().unwrap().len(), 1);
        assert_eq!(agents["agents"][0]["agent_id"], agent_id);
        assert_eq!(agents["agents"][0]["display_name"], "research-agent");
        assert_eq!(agents["agents"][0]["account_id"], account_id);

        spend(
            json!({
                "operation_key": "after-rename",
                "account_id": account_id,
                "amount": "10.00",
                "reason": "test purchase",
                "merchant": "Acme Cafe",
            })
            .to_string(),
            &state,
        )
        .expect("the same account and budget keep working after rename");
        assert_eq!(
            list_ledger(&state, &ReadScope::Owner)
                .unwrap()
                .transactions
                .len(),
            2
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn agents_list_tells_a_registered_role_from_the_display_name_fallback() {
        let (path, state, user) = rename_test_state("configured-role");
        register_named(&state, &user, "codex-workspace").unwrap();
        let design = registration_envelope("design", "dev", &user.user_id, Some("claude"));
        register_agent(serde_json::to_string(&design).unwrap(), &state).unwrap();

        let agents = route(authenticated_get_request("/agents"), &state).body;
        let listed = agents["agents"].as_array().unwrap();
        let named = |name: &str| {
            listed
                .iter()
                .find(|agent| agent["display_name"] == name)
                .unwrap_or_else(|| panic!("{name} listed in {agents}"))
        };
        let roleless = named("codex-workspace");
        assert_eq!(roleless["role"], "codex-workspace");
        assert!(roleless.get("configured_role").is_none(), "{roleless}");
        let design = named("claude/design");
        assert_eq!(design["role"], "design");
        assert_eq!(design["configured_role"], "design");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn role_agent_rename_accepts_the_role_or_the_same_harness_qualified_name() {
        let (path, state, user) = rename_test_state("rename-role");
        let envelope = registration_envelope("design", "dev", &user.user_id, Some("claude"));
        let registered =
            to_json(register_agent(serde_json::to_string(&envelope).unwrap(), &state).unwrap());
        let agent_id = registered["agent_id"].as_str().unwrap().to_string();
        let agents = route(authenticated_get_request("/agents"), &state).body;
        assert_eq!(agents["agents"][0]["display_name"], "claude/design");

        let qualified = rename_via_route(&state, &agent_id, "claude/research");
        assert_eq!(qualified.status, 200, "{}", qualified.body);
        assert_eq!(qualified.body["display_name"], "claude/research");

        let bare = rename_via_route(&state, &agent_id, "review");
        assert_eq!(bare.status, 200, "{}", bare.body);
        assert_eq!(bare.body["display_name"], "claude/review");

        let other_harness = rename_via_route(&state, &agent_id, "codex/review");
        assert_eq!(other_harness.status, 400, "{}", other_harness.body);
        let agents = route(authenticated_get_request("/agents"), &state).body;
        assert_eq!(agents["agents"][0]["harness"], "claude");
        assert_eq!(agents["agents"][0]["role"], "review");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn rename_revision_audit_is_visible_in_identity_history() {
        let (path, state, user) = rename_test_state("rename-history");
        let registered = register_named(&state, &user, "reserch-agent").unwrap();
        let agent_id = registered["agent_id"].as_str().unwrap();
        assert_eq!(
            rename_via_route(&state, agent_id, "research-agent").status,
            200
        );

        let history = route(
            authenticated_get_request(&format!("/agents/history?agent_id={agent_id}")),
            &state,
        );
        assert_eq!(history.status, 200, "{}", history.body);
        let body = history.body;
        assert_eq!(body["agent_id"], agent_id);
        assert_eq!(body["display_name"], "research-agent");
        assert_eq!(body["current_revision"], 1);
        let revision = &body["revisions"][0];
        assert_eq!(revision["actor"], user.user_id);
        assert_eq!(revision["reason"], "fix typo");
        assert!(revision["created_at"].as_str().is_some());
        assert_eq!(
            revision["changes"],
            json!([
                {"field": "agent_name", "old_value": "reserch-agent", "new_value": "research-agent"},
                {"field": "display_name", "old_value": "reserch-agent", "new_value": "research-agent"}
            ])
        );
        let aliases = body["fingerprint_aliases"].as_array().unwrap();
        assert_eq!(aliases.len(), 2);
        assert_eq!(aliases[0]["source"], "registration");
        assert_eq!(aliases[1]["source"], "rename");
        assert_eq!(
            aliases[1]["identity_fingerprint"],
            body["identity_fingerprint"]
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn reregistering_with_current_name_after_rename_is_idempotent_without_warning() {
        let (path, state, user) = rename_test_state("rename-current");
        let registered = register_named(&state, &user, "reserch-agent").unwrap();
        let agent_id = registered["agent_id"].as_str().unwrap();
        assert_eq!(
            rename_via_route(&state, agent_id, "research-agent").status,
            200
        );

        let first = register_named(&state, &user, "research-agent").unwrap();
        let second = register_named(&state, &user, "research-agent").unwrap();
        for resumed in [&first, &second] {
            assert_eq!(resumed["agent_id"], agent_id);
            assert_eq!(resumed["account_id"], registered["account_id"]);
            assert_eq!(resumed["identity_resolution"], "alias");
            assert!(resumed.get("warnings").is_none(), "{resumed}");
        }
        assert_eq!(first["version_id"], second["version_id"]);
        assert_eq!(
            route(authenticated_get_request("/agents"), &state).body["agents"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn reregistering_with_previous_name_resolves_with_warning_and_changes_nothing() {
        let (path, state, user) = rename_test_state("rename-previous");
        let registered = register_named(&state, &user, "reserch-agent").unwrap();
        let agent_id = registered["agent_id"].as_str().unwrap();
        assert_eq!(
            rename_via_route(&state, agent_id, "research-agent").status,
            200
        );

        let stale = register_named(&state, &user, "reserch-agent").unwrap();
        assert_eq!(stale["agent_id"], agent_id);
        assert_eq!(stale["account_id"], registered["account_id"]);
        assert_eq!(stale["version_id"], registered["version_id"]);
        assert_eq!(stale["identity_resolution"], "alias");
        let warning = &stale["warnings"][0];
        assert_eq!(warning["code"], "stale_agent_identity");
        assert_eq!(warning["current_display_name"], "research-agent");
        assert!(warning["message"]
            .as_str()
            .unwrap()
            .contains("research-agent"));

        let history = route(
            authenticated_get_request(&format!("/agents/history?agent_id={agent_id}")),
            &state,
        )
        .body;
        assert_eq!(history["display_name"], "research-agent");
        assert_eq!(history["current_revision"], 1);
        assert_eq!(history["fingerprint_aliases"].as_array().unwrap().len(), 2);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn reregistering_a_never_renamed_agent_is_idempotent() {
        let (path, state, user) = rename_test_state("register-idempotent");
        let first = register_named(&state, &user, "plain-agent").unwrap();
        assert_eq!(first["identity_resolution"], "created");
        let second = register_named(&state, &user, "plain-agent").unwrap();

        assert_eq!(second["identity_resolution"], "reused");
        assert_eq!(second["agent_id"], first["agent_id"]);
        assert_eq!(second["version_id"], first["version_id"]);
        assert_eq!(second["account_id"], first["account_id"]);
        assert!(second.get("session_id").is_none());
        assert!(second.get("warnings").is_none(), "{second}");
        assert_eq!(
            route(authenticated_get_request("/agents"), &state).body["agents"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // A new version label under the same identity reuses the agent and
        // account but records a distinct immutable version.
        let envelope = simple_registration_envelope("plain-agent", "v2", &user.user_id);
        let next_version =
            to_json(register_agent(serde_json::to_string(&envelope).unwrap(), &state).unwrap());
        assert_eq!(next_version["identity_resolution"], "reused");
        assert_eq!(next_version["agent_id"], first["agent_id"]);
        assert_ne!(next_version["version_id"], first["version_id"]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn rename_rejects_collisions_with_other_agents_and_never_merges() {
        let (path, state, user) = rename_test_state("rename-collision");
        let alpha = register_named(&state, &user, "alpha-agent").unwrap();
        let beta = register_named(&state, &user, "beta-agent").unwrap();
        let alpha_id = alpha["agent_id"].as_str().unwrap();
        let beta_id = beta["agent_id"].as_str().unwrap();

        let fingerprint_collision = rename_via_route(&state, alpha_id, "beta-agent");
        assert_eq!(fingerprint_collision.status, 409);
        assert_eq!(
            fingerprint_collision.body["error_code"],
            "agent_rename_identity_collision"
        );

        let name_collision = rename_via_route(&state, alpha_id, "  Beta-Agent ");
        assert_eq!(name_collision.status, 409);
        assert_eq!(
            name_collision.body["error_code"],
            "agent_rename_name_conflict"
        );

        // beta's previous name stays reserved for beta.
        assert_eq!(rename_via_route(&state, beta_id, "gamma-agent").status, 200);
        let reserved = rename_via_route(&state, alpha_id, "BETA-agent");
        assert_eq!(reserved.status, 409);
        assert_eq!(reserved.body["error_code"], "agent_rename_name_reserved");
        let reserved_registration = register_named(&state, &user, "Beta-Agent").unwrap_err();
        assert!(reserved_registration
            .to_string()
            .contains("reserved as a previous name"));

        let agents = route(authenticated_get_request("/agents"), &state).body;
        let names = agents["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| agent["display_name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["alpha-agent", "gamma-agent"]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn rename_requires_human_owner_capability_and_only_accepts_labels() {
        let (path, state, user) = rename_test_state("rename-guard");
        let registered = register_named(&state, &user, "guarded-agent").unwrap();
        let agent_id = registered["agent_id"].as_str().unwrap();
        let body = json!({ "agent_id": agent_id, "name": "renamed", "reason": "x" });

        // The agent credential (agent sessions, the unified MCP) cannot rename.
        let token =
            credential_routes::active_token(&state, registered["account_id"].as_str().unwrap());
        let agent_only = route(
            credential_request_with_body("POST", "/agents/rename", &token, body.clone()),
            &state,
        );
        assert_eq!(agent_only.status, 403);
        assert_eq!(
            agent_only.body["error_code"],
            OWNER_AUTHORITY_REQUIRED_ERROR_CODE
        );
        // The owner bearer alone, even with the retired capability, needs the
        // owner's confirmation.
        deny_presence(&state);
        let refused = route(rename_http_request(body.clone()), &state);
        assert_eq!(refused.status, 403);
        assert_eq!(refused.body["error_code"], "owner_presence_denied");
        state.presence.set_provider(Arc::new(
            owner_presence::FixtureProvider::parse("confirm").unwrap(),
        ));
        let mut no_bearer = rename_http_request(body);
        no_bearer.headers.remove("authorization");
        assert_eq!(route(no_bearer, &state).status, 401);

        for immutable in [
            json!({ "agent_id": agent_id, "name": "renamed", "reason": "x", "owner": "usr_other" }),
            json!({ "agent_id": agent_id, "name": "renamed", "reason": "x", "agent_kind": "other" }),
            json!({ "agent_id": agent_id, "name": "renamed", "reason": "x", "version_label": "v2" }),
            json!({ "agent_id": agent_id, "name": " ", "reason": "x" }),
            json!({ "agent_id": agent_id, "name": "renamed", "reason": "" }),
            json!({ "agent_id": agent_id, "name": "guarded-agent", "reason": "no-op" }),
        ] {
            let response = route(rename_http_request(immutable.clone()), &state);
            assert_eq!(response.status, 400, "{immutable}: {}", response.body);
        }
        let missing = route(
            rename_http_request(
                json!({ "agent_id": "agt_missing00000", "name": "n", "reason": "x" }),
            ),
            &state,
        );
        assert_eq!(missing.status, 404);

        // Another owner cannot rename or read history for this agent.
        init(
            json!({ "username": "bob-example", "display_name": "Bob", "email": "bob@example.com" })
                .to_string(),
            &state,
        )
        .expect("init should select bob");
        assert_eq!(rename_via_route(&state, agent_id, "bobs-agent").status, 404);
        assert_eq!(
            route(
                authenticated_get_request(&format!("/agents/history?agent_id={agent_id}")),
                &state
            )
            .status,
            400
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registering_a_new_identity_under_an_existing_name_returns_display_name_conflict() {
        let (path, state, user) = rename_test_state("display-name-conflict");
        let alpha = register_named(&state, &user, "alpha-agent").unwrap();

        for variant in ["Alpha-Agent", "  ALPHA-AGENT "] {
            let envelope = simple_registration_envelope(variant, "dev", &user.user_id);
            let response = route(
                authenticated_json_request(
                    "/agents/register",
                    serde_json::to_value(&envelope).unwrap(),
                ),
                &state,
            );
            assert_eq!(response.status, 409, "{variant}: {}", response.body);
            assert_eq!(response.body["error_code"], "display_name_conflict");
            assert_eq!(
                response.body["details"]["existing_agent_id"],
                alpha["agent_id"]
            );
            assert_eq!(
                response.body["details"]["existing_display_name"],
                "alpha-agent"
            );
        }

        // The identical identity still re-registers idempotently.
        let again = register_named(&state, &user, "alpha-agent").unwrap();
        assert_eq!(again["identity_resolution"], "reused");
        assert_eq!(again["agent_id"], alpha["agent_id"]);

        // A different owner may use the same name.
        let bob = init(
            json!({ "username": "bob-example", "display_name": "Bob", "email": "bob@example.com" })
                .to_string(),
            &state,
        )
        .expect("init should select bob");
        let bobs = register_named(&state, &bob, "alpha-agent").unwrap();
        assert_eq!(bobs["identity_resolution"], "created");
        assert_ne!(bobs["agent_id"], alpha["agent_id"]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registration_guidance_documents_rename_and_alias_resolution() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-guidance-rename-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let guidance = route(
            public_request("GET", "/.well-known/hubu-agent-registration.json"),
            &state,
        )
        .body;
        assert_eq!(guidance["protocol_version"], "hubu-agent-registration-v1");
        assert_eq!(guidance["rename"]["actor"], "human_owner_only");
        assert_eq!(guidance["rename"]["endpoint"], "POST /agents/rename");
        assert_eq!(
            guidance["rename"]["owner_presence"],
            OWNER_PRESENCE_GUIDANCE
        );
        assert!(
            guidance["identity_resolution"]["after_rename"]["previous_name"]
                .as_str()
                .unwrap()
                .contains("stale_agent_identity")
        );
        assert_eq!(
            guidance["identity_resolution"]["name_normalization"],
            "trimmed, case-insensitive"
        );
        assert!(guidance["identity_resolution"]["unique_names"]
            .as_str()
            .unwrap()
            .contains("display_name_conflict"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn released_codex_envelope_resolves_to_existing_account_and_budget() {
        // Recorded with the released v0.3.0 CLI against a disposable stack.
        let recorded = include_str!("tests/fixtures/v030-codex-registration.json");
        let envelope: RegistrationEnvelope = serde_json::from_str(recorded).unwrap();
        let (path, state, owner) = rename_test_state("v030-replay");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE users SET pub_id = ?1 WHERE pub_id = ?2",
                [
                    envelope.identity.payload["owner"]["pub_id"]
                        .as_str()
                        .unwrap(),
                    &owner.user_id,
                ],
            )
            .unwrap();
        let first = register_agent(recorded.into(), &state).unwrap();
        let budget = create_test_agent_budget(&state, &first.agent_id, 500);
        drop(state);
        let state = ServerState::new_with_db_path(&path).unwrap();
        let replay = register_agent(
            json!({"name":"legacy-design","version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(replay.identity_resolution, "reused");
        assert_eq!(replay.agent_id, first.agent_id);
        assert_eq!(replay.account_id, first.account_id);
        assert_eq!(budget.budget.agent_id, replay.agent_id);
        let agents = route(
            credential_request("GET", "/agents", TEST_AUTH_TOKEN),
            &state,
        );
        assert_eq!(agents.status, 200);
        assert_eq!(agents.body["agents"][0]["harness"], "codex");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn registration_guidance_is_available_for_agents() {
        let path = std::env::temp_dir().join(format!("hubu-api-guidance-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");

        for path in [
            "/registration/guidance",
            "/.well-known/hubu-agent-registration.json",
        ] {
            let response = route(public_request("GET", path), &state);

            assert_eq!(response.status, 200);
            assert_eq!(
                response.body["protocol_version"],
                "hubu-agent-registration-v1"
            );
            assert_eq!(response.body["fingerprint"]["algorithm"], "sha256");
            assert_eq!(response.body["signature_policy"], "not_supported");
            assert!(response.body["human_inputs"]
                .as_array()
                .expect("human_inputs should be an array")
                .iter()
                .any(|field| field["name"] == "agent_name"));
            assert!(response.body["identity_payload"]["required"]
                .as_array()
                .expect("identity required fields should be an array")
                .iter()
                .any(|field| field == "owner"));
            assert!(response.body["version_payload"]["required"]
                .as_array()
                .expect("version required fields should be an array")
                .iter()
                .any(|field| field == "identity_fingerprint"));
        }

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn version_metadata_is_public_and_complete() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-version-info-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");

        let response = route(public_request("GET", "/version"), &state);

        assert_eq!(response.status, 200);
        assert_eq!(response.body["executor_receipt_cost_basis_v1"], true);
        assert_eq!(
            response.body["product_version"],
            build_info().product_version
        );
        assert_eq!(response.body["executor_contract"], "hubu-spend-executor-v5");
        assert!(response.body["source_commit"]
            .as_str()
            .is_some_and(|value| !value.is_empty()));

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn user_list_returns_registered_human_users() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-user-list-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let alice_response = route(
            authenticated_json_request(
                "/init",
                json!({
                    "username": "alice-example",
                    "display_name": "Alice Example",
                    "email": "alice@example.com",
                }),
            ),
            &state,
        );
        assert_eq!(alice_response.status, 200);
        route(
            authenticated_json_request(
                "/init",
                json!({
                    "username": "bob-example",
                    "display_name": "Bob Example",
                    "email": "bob@example.com",
                }),
            ),
            &state,
        );

        let list_response = route(authenticated_get_request("/users"), &state);

        assert_eq!(list_response.status, 200);
        let users = list_response.body["users"]
            .as_array()
            .expect("users should be an array");
        assert_eq!(
            users
                .iter()
                .filter(|user| user["current"].as_bool() == Some(true))
                .count(),
            1
        );
        let alice = users
            .iter()
            .find(|user| user["username"] == "alice-example")
            .expect("alice should be listed");
        let bob = users
            .iter()
            .find(|user| user["username"] == "bob-example")
            .expect("bob should be listed");
        assert_eq!(alice["user_id"], alice_response.body["user_id"]);
        assert_eq!(alice["current"], false);
        assert_eq!(bob["display_name"], "Bob Example");
        assert_eq!(bob["current"], true);
        assert!(bob["created_at"].as_str().is_some());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn duplicate_user_email_returns_helpful_error() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-duplicate-email-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let first = route(
            authenticated_json_request(
                "/init",
                json!({
                    "username": "alice",
                    "display_name": "Alice Example",
                    "email": "alice@example.com",
                }),
            ),
            &state,
        );
        assert_eq!(first.status, 200);

        let duplicate = route(
            authenticated_json_request(
                "/init",
                json!({
                    "username": "alice-2",
                    "display_name": "Alice Duplicate",
                    "email": "Alice@Example.com",
                }),
            ),
            &state,
        );

        assert_eq!(duplicate.status, 400);
        assert!(duplicate.body["error"]
            .as_str()
            .expect("error should be a string")
            .contains("email `alice@example.com` is already registered"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn protected_routes_require_local_bearer_authorization() {
        let path = std::env::temp_dir().join(format!("hubu-api-auth-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");

        let response = route(public_request("GET", "/user"), &state);

        assert_eq!(response.status, 401);
        assert!(response.body["error"]
            .as_str()
            .expect("error should be a string")
            .contains("missing authorization bearer token"));
        std::fs::remove_file(path).ok();
    }

    fn credential_request_with_body(
        method: &str,
        path: &str,
        token: &str,
        body: Value,
    ) -> HttpRequest {
        let mut request = credential_request(method, path, token);
        request.body = body.to_string();
        request
    }

    fn credential_request(method: &str, path: &str, token: &str) -> HttpRequest {
        let (path, query) = split_path_and_query(path);
        let mut headers = HashMap::new();
        headers.insert("host".to_string(), "127.0.0.1:8787".to_string());
        headers.insert("authorization".to_string(), format!("Bearer {token}"));
        if method == "POST" {
            headers.insert("content-type".to_string(), "application/json".to_string());
        }
        HttpRequest {
            method: method.to_string(),
            path,
            query,
            headers,
            body: if method == "POST" {
                "{}".to_string()
            } else {
                String::new()
            },
        }
    }

    /// One concrete request per route declared in `ROUTE_ACCESS`, with the
    /// declared pattern it must resolve to.
    const ROUTE_SAMPLES: &[(&str, &str, &str)] = &[
        ("POST", "/spend/authorize", "/spend/authorize"),
        ("POST", "/spend", "/spend"),
        ("POST", "/spend/void", "/spend/void"),
        ("GET", "/spend/approval", "/spend/approval"),
        ("GET", "/budgets", "/budgets"),
        ("GET", "/budgets?all=true", "/budgets"),
        ("GET", "/ledger", "/ledger"),
        ("GET", "/ledger/transactions", "/ledger/transactions"),
        ("GET", "/ledger/summary", "/ledger/summary"),
        ("GET", "/spend/authorizations", "/spend/authorizations"),
        (
            "GET",
            "/spend/authorizations/show",
            "/spend/authorizations/show",
        ),
        ("GET", "/watch", "/watch"),
        ("GET", "/agents", "/agents"),
        ("GET", "/agents?all=true", "/agents"),
        ("GET", "/user", "/user"),
        ("GET", "/registration/owner", "/registration/owner"),
        ("GET", "/policies", "/policies"),
        ("GET", "/policies/show", "/policies/show"),
        ("POST", "/agents/register", "/agents/register"),
        ("POST", "/agents/sessions", "/agents/sessions"),
        ("POST", "/agents/sessions/end", "/agents/sessions/end"),
        ("GET", "/users", "/users"),
        ("POST", "/init", "/init"),
        ("POST", "/user/spending-target", "/user/spending-target"),
        ("GET", "/user/spending-target", "/user/spending-target"),
        (
            "POST",
            "/user/spending-target/revoke",
            "/user/spending-target/revoke",
        ),
        ("POST", "/agents/rename", "/agents/rename"),
        ("GET", "/agents/history", "/agents/history"),
        (
            "POST",
            "/agents/registration-credentials",
            "/agents/registration-credentials",
        ),
        ("POST", "/agents/confirm", "/agents/confirm"),
        (
            "POST",
            "/agents/credential/revoke",
            "/agents/credential/revoke",
        ),
        (
            "POST",
            "/agents/credential/rotate",
            "/agents/credential/rotate",
        ),
        ("GET", "/policies/export", "/policies/export"),
        ("GET", "/policies/history", "/policies/history"),
        ("GET", "/policies/diff", "/policies/diff"),
        ("POST", "/policies", "/policies"),
        ("POST", "/budgets", "/budgets"),
        ("POST", "/budgets/revoke", "/budgets/revoke"),
        (
            "POST",
            "/budgets/bgt_0123456789ab/versions",
            "/budgets/{budget_id}/versions",
        ),
        (
            "GET",
            "/budgets/bgt_0123456789ab/versions",
            "/budgets/{budget_id}/versions",
        ),
        ("POST", "/spend/approval/resolve", "/spend/approval/resolve"),
        ("GET", "/governance/summary", "/governance/summary"),
        ("GET", "/governance/records", "/governance/records"),
        (
            "GET",
            "/governance/records/gov_0123456789ab",
            "/governance/records/{record_id}",
        ),
        (
            "POST",
            "/spend/executor/validate",
            "/spend/executor/validate",
        ),
        ("GET", "/spend/claims/show", "/spend/claims/show"),
        (
            "GET",
            "/spend/claims/reconciliation",
            "/spend/claims/reconciliation",
        ),
        ("POST", "/spend/executor/resolve", "/spend/executor/resolve"),
        ("POST", "/spend/executor/claim", "/spend/executor/claim"),
        ("GET", "/spend/executor/claim", "/spend/executor/claim"),
        (
            "GET",
            "/spend/executor/reconciliation",
            "/spend/executor/reconciliation",
        ),
        ("POST", "/spend/executor/settle", "/spend/executor/settle"),
        ("POST", "/spend/executor/release", "/spend/executor/release"),
        ("POST", "/spend/approval/prompt", "/spend/approval/prompt"),
        ("GET", "/owner/presence", "/owner/presence"),
        ("GET", "/governance/overrides", "/governance/overrides"),
        ("POST", "/governance/overrides", "/governance/overrides"),
        (
            "GET",
            "/governance/owner-presence",
            "/governance/owner-presence",
        ),
    ];

    fn declared_access(method: &str, pattern: &str) -> Option<RouteAccess> {
        ROUTE_ACCESS
            .iter()
            .find(|(m, p, _)| *m == method && *p == pattern)
            .map(|(_, _, access)| *access)
    }

    fn is_owner_authority_rejection(response: &HttpResponse) -> bool {
        response.status == 403 && response.body["error_code"] == OWNER_AUTHORITY_REQUIRED_ERROR_CODE
    }

    #[test]
    fn agent_credential_reaches_only_declared_agent_routes() {
        let (path, state) = credential_routes::temp_state("classes");
        let tokens = [("design", 21), ("research", 23)].map(|(name, seed)| {
            let (credential, agent) = credential_routes::pending_agent(&state, name, seed);
            assert_eq!(
                credential_routes::confirm(&state, agent["agent_id"].as_str().unwrap()).status,
                200
            );
            credential.token
        });
        for (method, sample, pattern) in ROUTE_SAMPLES {
            let access = declared_access(method, pattern)
                .unwrap_or_else(|| panic!("{method} {pattern} has no declared credential class"));
            assert_eq!(
                route_access(method, split_path_and_query(sample).0.as_str()),
                access,
                "{method} {sample} must resolve to its declaration {pattern}"
            );

            for token in &tokens {
                let agent = route(credential_request(method, sample, token), &state);
                assert!(!agent.body.to_string().contains(token));
                match access {
                    RouteAccess::Executor => {
                        assert_eq!(agent.body["error_code"], "executor_credential_invalid")
                    }
                    RouteAccess::Agent => assert!(
                        !is_owner_authority_rejection(&agent) && agent.status != 401,
                        "agent credential must reach {method} {sample}: {:?}",
                        agent.body
                    ),
                    RouteAccess::OwnerBearer
                    | RouteAccess::OwnerAction
                    | RouteAccess::RegistrationContext => {
                        assert!(
                            is_owner_authority_rejection(&agent),
                            "agent credential must be rejected on {method} {sample}: {} {:?}",
                            agent.status,
                            agent.body
                        );
                        assert_eq!(agent.body["retry_guidance"]["action"], "ask_owner");
                    }
                }
            }

            let mut probe = credential_request(method, sample, TEST_AUTH_TOKEN);
            probe.headers.insert(
                "authorization".into(),
                format!(
                    "Hubu-Executor {}",
                    TEST_BOOTSTRAP.1.executor_token().as_str()
                ),
            );
            let executor = route(probe, &state);
            assert_eq!(
                executor.status != 401,
                access == RouteAccess::Executor,
                "{method} {sample} {:?}",
                executor.body
            );
            assert!(!executor
                .body
                .to_string()
                .contains(TEST_BOOTSTRAP.1.executor_token().as_str()));
            let owner = route(credential_request(method, sample, TEST_AUTH_TOKEN), &state);
            if access == RouteAccess::Executor {
                assert_eq!(owner.body["error_code"], "executor_credential_invalid");
                assert!(!executor.body["error"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("no route for"));
                continue;
            }
            assert!(
                !is_owner_authority_rejection(&owner) && owner.status != 401,
                "owner credential must reach {method} {sample}: {:?}",
                owner.body
            );
            let error = owner.body["error"].as_str().unwrap_or_default();
            assert!(
                !error.starts_with("no route for"),
                "{method} {sample} is declared but not routed"
            );
            assert!(!owner.body.to_string().contains(TEST_AUTH_TOKEN));
        }
        for (method, pattern, _) in ROUTE_ACCESS {
            assert!(
                ROUTE_SAMPLES
                    .iter()
                    .any(|(m, _, p)| m == method && p == pattern),
                "{method} {pattern} is declared but has no sample request"
            );
        }
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn executor_secret_is_refused_for_public_unknown_and_owner_action_routes() {
        let (_path, state) = credential_routes::temp_state("executor_boundaries");
        for path in [
            "/health",
            "/version",
            "/registration/guidance",
            "/.well-known/hubu-agent-registration.json",
            "/spend/executor/guidance",
            "/.well-known/hubu-spend-executor.json",
            "/unknown",
        ] {
            let mut request = public_request("GET", path);
            request.headers.insert(
                "authorization".into(),
                format!(
                    "Hubu-Executor {}",
                    TEST_BOOTSTRAP.1.executor_token().as_str()
                ),
            );
            let response = route(request, &state);
            assert_eq!(response.status, 401, "{path}");
        }
        for path in ["/spend/executor/settle", "/spend/executor/release"] {
            let mut request = authenticated_json_request(
                path,
                json!({"claim_id":"unknown","provider_reference":"test","evidence":"test"}),
            );
            request.headers.insert(
                "authorization".into(),
                format!(
                    "Hubu-Executor {}",
                    TEST_BOOTSTRAP.1.executor_token().as_str()
                ),
            );
            assert_eq!(effective_route_access(&request), RouteAccess::OwnerAction);
            assert_eq!(route(request, &state).status, 401);
        }
    }

    #[test]
    fn shared_credential_is_retired_on_every_route() {
        let (_path, mut state) = credential_routes::temp_state("retired");
        let custom = "retired-operator-supplied-fixture";
        state.auth.retired_agent_hashes.push(hash_token(custom));
        for (method, path) in ROUTE_SAMPLES
            .iter()
            .map(|(method, path, _)| (*method, *path))
            .chain([
                ("GET", "/health"),
                ("GET", "/version"),
                ("GET", "/registration/guidance"),
                ("GET", "/.well-known/hubu-agent-registration.json"),
                ("GET", "/spend/executor/guidance"),
                ("GET", "/.well-known/hubu-spend-executor.json"),
                ("GET", "/unknown"),
            ])
        {
            for token in [RETIRED_TEST_TOKEN, custom] {
                let response = route(credential_request(method, path, token), &state);
                assert_eq!(response.status, 401, "{method} {path}");
                assert_eq!(response.body["error_code"], "agent_credential_revoked");
                let message = response.body["error"].as_str().unwrap();
                assert!(
                    message.contains("hubu init <harness>")
                        && message.contains("hubu agent confirm --pending")
                );
                assert!(!response.body.to_string().contains(token));
            }
        }
        std::fs::remove_file(_path).ok();
    }

    #[test]
    fn agent_credential_is_denied_on_undeclared_routes() {
        let (path, state) = credential_routes::temp_state("deny");
        let (agent, registered) = credential_routes::pending_agent(&state, "unknown-route", 35);
        assert_eq!(
            credential_routes::confirm(&state, registered["agent_id"].as_str().unwrap()).status,
            200
        );
        for (method, path) in [("GET", "/not-a-route"), ("POST", "/budgets/raise")] {
            assert_eq!(route_access(method, path), RouteAccess::OwnerAction);
            let response = route(credential_request(method, path, &agent.token), &state);
            assert!(is_owner_authority_rejection(&response));
        }
        std::fs::remove_file(path).ok();
    }

    /// Fails when a route arm is added to `route` without a declaration in
    /// `ROUTE_ACCESS` (and a sample in `ROUTE_SAMPLES`).
    #[test]
    fn every_route_declares_its_credential_class() {
        let source = include_str!("lib.rs");
        let start = source
            .find("let result = match (request.method.as_str(), request.path.as_str()) {")
            .expect("route dispatch start");
        let end = start
            + source[start..]
                .find("_ => Err(anyhow!(\"no route for")
                .expect("route dispatch end");
        let dispatch = &source[start..end];
        let mut found = Vec::new();
        let mut guarded = Vec::new();
        for method in ["GET", "POST"] {
            let needle = format!("(\"{method}\", ");
            let mut rest = dispatch;
            while let Some(index) = rest.find(&needle) {
                rest = &rest[index + needle.len()..];
                let path = if let Some(literal) = rest.strip_prefix('"') {
                    literal[..literal.find('"').expect("closing quote")].to_string()
                } else if let Some(constant) = rest.strip_prefix("agent_identity::") {
                    match &constant[..constant.find(')').expect("closing paren")] {
                        "AGENT_RENAME_ROUTE" => agent_identity::AGENT_RENAME_ROUTE.to_string(),
                        "AGENT_IDENTITY_HISTORY_ROUTE" => {
                            agent_identity::AGENT_IDENTITY_HISTORY_ROUTE.to_string()
                        }
                        other => panic!("unknown route constant {other}; declare it"),
                    }
                } else if let Some(constant) = rest.strip_prefix("agent_credentials::") {
                    match &constant[..constant.find(')').expect("closing paren")] {
                        "REGISTRATION_CREDENTIALS_ROUTE" => {
                            agent_credentials::REGISTRATION_CREDENTIALS_ROUTE.to_string()
                        }
                        "AGENT_CONFIRM_ROUTE" => agent_credentials::AGENT_CONFIRM_ROUTE.to_string(),
                        "AGENT_CREDENTIAL_REVOKE_ROUTE" => {
                            agent_credentials::AGENT_CREDENTIAL_REVOKE_ROUTE.to_string()
                        }
                        "AGENT_CREDENTIAL_ROTATE_ROUTE" => {
                            agent_credentials::AGENT_CREDENTIAL_ROTATE_ROUTE.to_string()
                        }
                        other => panic!("unknown route constant {other}; declare it"),
                    }
                } else if rest.starts_with("_)") {
                    let guard = &rest[..rest.find("=>").expect("guard arm")];
                    guarded.push(format!("{method} {}", guard.trim()));
                    continue;
                } else {
                    panic!(
                        "unrecognized route arm near `{}`",
                        &rest[..40.min(rest.len())]
                    );
                };
                found.push((method, path));
            }
        }
        assert!(
            found.len() > 40,
            "route scan found only {} routes",
            found.len()
        );
        for (method, path) in found {
            let request = public_request(method, &path);
            if is_public_route(&request) {
                continue;
            }
            assert!(
                declared_access(method, &path).is_some(),
                "{method} {path} has no credential class in ROUTE_ACCESS"
            );
        }
        // Pattern routes dispatched through guards; each must map to a
        // declared pattern above.
        assert_eq!(
            guarded,
            vec![
                "GET _) if matches!(scope, ReadScope::Account { .. })".to_string(),
                "GET _) if budget_versions_public_id.is_some()".to_string(),
                "GET _) if governance::is_read_path(&request.path)".to_string(),
                "POST _) if budget_versions_public_id.is_some()".to_string(),
            ],
            "a new guarded route arm needs a ROUTE_ACCESS pattern and an entry here"
        );
    }

    #[test]
    fn protected_routes_reject_browser_origin_requests() {
        let path = std::env::temp_dir().join(format!("hubu-api-origin-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let mut request = authenticated_get_request("/user");
        request
            .headers
            .insert("origin".to_string(), "https://example.test".to_string());

        let response = route(request, &state);

        assert_eq!(response.status, 401);
        assert!(response.body["error"]
            .as_str()
            .expect("error should be a string")
            .contains("browser-origin requests"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registration_envelope_registers_agent() {
        let path = std::env::temp_dir().join(format!("hubu-api-envelope-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "username": "alice-example",
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create user");
        let envelope = simple_registration_envelope("protocol-agent", "dev", &user.user_id);

        let agent = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect("protocol envelope should register");

        assert!(agent.agent_id.starts_with("agt_"));
        assert_eq!(agent.user_id, user.user_id);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registration_envelope_rejects_tampered_identity_payload() {
        let path = std::env::temp_dir().join(format!("hubu-api-identity-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create user");
        let mut envelope = simple_registration_envelope("protocol-agent", "dev", &user.user_id);
        envelope.identity.payload["agent_name"] = json!("different-agent");

        let error = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect_err("tampered identity payload should fail");

        assert!(error.to_string().contains("identity fingerprint mismatch"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registration_envelope_rejects_tampered_version_payload() {
        let path = std::env::temp_dir().join(format!("hubu-api-version-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create user");
        let mut envelope = simple_registration_envelope("protocol-agent", "dev", &user.user_id);
        envelope.version.payload["version_label"] = json!("v2");

        let error = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect_err("tampered version payload should fail");

        assert!(error.to_string().contains("version fingerprint mismatch"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registration_envelope_rejects_missing_required_runtime() {
        let path = std::env::temp_dir().join(format!("hubu-api-runtime-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create user");
        let mut envelope = simple_registration_envelope("protocol-agent", "dev", &user.user_id);
        envelope
            .version
            .payload
            .as_object_mut()
            .expect("version payload should be an object")
            .remove("runtime");
        envelope.version.fingerprint = fingerprint_payload(&envelope.version.payload);

        let error = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect_err("missing runtime should fail");

        assert!(error
            .to_string()
            .contains("version payload missing object field `runtime`"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registration_envelope_rejects_missing_required_hubu_client() {
        let path = std::env::temp_dir().join(format!("hubu-api-client-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create user");
        let mut envelope = simple_registration_envelope("protocol-agent", "dev", &user.user_id);
        envelope
            .version
            .payload
            .as_object_mut()
            .expect("version payload should be an object")
            .remove("hubu_client");
        envelope.version.fingerprint = fingerprint_payload(&envelope.version.payload);

        let error = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect_err("missing hubu_client should fail");

        assert!(error
            .to_string()
            .contains("version payload missing object field `hubu_client`"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registration_envelope_rejects_non_current_owner_user_id() {
        let path = std::env::temp_dir().join(format!("hubu-api-owner-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create user");
        let envelope = simple_registration_envelope("protocol-agent", "dev", "usr_wrongowner");

        let error = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect_err("owner mismatch should fail");

        assert!(error
            .to_string()
            .contains("identity payload owner.pub_id must match the current Hubu user"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn registration_envelope_cannot_select_a_different_existing_user() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-current-owner-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let alice = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create first user");
        init(
            json!({
                "display_name": "Bob Example",
                "email": "bob@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create and select second user");
        let envelope = simple_registration_envelope("protocol-agent", "dev", &alice.user_id);

        let error = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect_err("registration should not be able to choose another user");

        assert!(error
            .to_string()
            .contains("identity payload owner.pub_id must match the current Hubu user"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn duplicate_agent_registration_reuses_existing_records() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-duplicate-agent-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create user");
        let envelope = simple_registration_envelope("protocol-agent", "dev", &user.user_id);

        let first = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect("first registration should succeed");
        let second = register_agent(
            serde_json::to_string(&envelope).expect("envelope should serialize"),
            &state,
        )
        .expect("matching registration should reuse the existing agent");

        assert_eq!(first.identity_resolution, "created");
        assert_eq!(second.identity_resolution, "reused");
        assert_eq!(second.agent_id, first.agent_id);
        assert_eq!(second.version_id, first.version_id);
        assert_eq!(second.account_id, first.account_id);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn agent_list_defaults_to_current_user_and_all_flag_expands_scope() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-agent-list-scope-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "username": "alice-example",
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create alice");
        let agent = register_agent(
            json!({
                "name": "alice-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("alice agent should register");
        init(
            json!({
                "username": "bob-example",
                "display_name": "Bob Example",
                "email": "bob@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create and select bob");

        let current_only = route(authenticated_get_request("/agents"), &state);
        assert_eq!(current_only.status, 200);
        assert!(current_only.body["agents"]
            .as_array()
            .expect("agents should be an array")
            .is_empty());

        let all_agents = route(authenticated_get_request("/agents?all=true"), &state);
        assert_eq!(all_agents.status, 200);
        let agents = all_agents.body["agents"]
            .as_array()
            .expect("agents should be an array");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0]["agent_id"], agent.agent_id);
        assert_eq!(agents[0]["owner_username"], "alice-example");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn init_user_is_shown_on_payment_and_ledger_records() {
        let path = std::env::temp_dir().join(format!("hubu-api-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": "settlement-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register under initialized user");
        assert_eq!(agent.user_id, user.user_id);

        add_policy(
            json!({
                "daily_limit": "50.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should be added under initialized user");

        create_test_agent_budget(&state, &agent.agent_id, 10_000);

        let spend = spend(
            json!({
                "operation_key": "owner-metadata-job",
                "account_id": agent.account_id,
                "amount": "25.00",
                "reason": "test purchase",
                "merchant": "Acme Cafe",
            })
            .to_string(),
            &state,
        )
        .expect("spend should be approved and paid");
        let payment = spend.payment.expect("allowed spend should pay");
        assert_eq!(payment.owner_user_id, user.user_id);
        assert_eq!(payment.owner_user_name, "Alice Example");
        let budget_hold = spend
            .budget_hold
            .expect("allowed spend should reserve budget");
        assert_eq!(budget_hold.status, "settled");
        assert_eq!(budget_hold.consumed_amount.whole_cents(), 2_500);
        assert_eq!(budget_hold.frozen_amount.whole_cents(), 0);
        assert_eq!(budget_hold.remaining_amount.whole_cents(), 7_500);

        let ledger = list_ledger(&state, &ReadScope::Owner).expect("ledger should list");
        assert_eq!(ledger.transactions.len(), 1);
        let transaction = &ledger.transactions[0];
        assert_eq!(transaction.owner_user_id, user.user_id);
        assert_eq!(transaction.owner_user_name, "Alice Example");
        assert!(transaction.entries.iter().all(|entry| {
            entry.owner_user_id == user.user_id && entry.owner_user_name == "Alice Example"
        }));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn agent_budget_is_listed_and_used_for_spend() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-agent-budget-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": "agent-budget-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register under initialized user");
        let agent_pub_id = agent.agent_id.clone();

        add_policy(
            json!({
                "daily_limit": "50.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should be added under initialized user");

        let agent_budget = create_budget(
            json!({
                "agent_id": agent_pub_id.clone(),
                "amount": "30.00",
            })
            .to_string(),
            &state,
        )
        .expect("agent budget should be created");
        assert!(agent_budget.budget.budget_id.starts_with("bgt_"));
        assert_eq!(agent_budget.budget.agent_id, agent_pub_id);

        let budgets = list_budgets(&state, false).expect("budgets should list");
        assert_eq!(budgets.budgets.len(), 1);
        assert!(budgets
            .budgets
            .iter()
            .any(|budget| budget.agent_id == agent_pub_id));

        let spend = spend(
            json!({
                "operation_key": "agent-budget-job",
                "account_id": agent.account_id,
                "amount": "25.00",
                "reason": "agent budget purchase",
                "merchant": "Acme Cafe",
            })
            .to_string(),
            &state,
        )
        .expect("spend should use the agent budget");
        let budget_hold = spend
            .budget_hold
            .expect("allowed spend should reserve budget");
        assert!(budget_hold.budget_id.starts_with("bgt_"));
        assert_eq!(budget_hold.consumed_amount.whole_cents(), 2_500);
        assert_eq!(budget_hold.remaining_amount.whole_cents(), 500);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn removed_budget_series_endpoint_has_no_route_or_side_effects() {
        let directory = tempfile::tempdir().unwrap();
        let state = ServerState::new_with_db_path(directory.path().join("hubu.sqlite")).unwrap();
        let response = route(
            authenticated_json_request(
                "/budgets/series",
                json!({
                    "amount": "10.00", "recurrence": "daily", "period_count": 2
                }),
            ),
            &state,
        );
        assert_ne!(response.status, 200);
        assert_eq!(response.body["error"], "no route for POST /budgets/series");
        assert!(state
            .governance
            .lock()
            .unwrap()
            .load_budgets()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn budget_admin_routes_keep_memory_and_storage_unchanged_on_write_failure() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("admin-failure.sqlite");
        let state = ServerState::new_with_db_path(&path).unwrap();
        init(
            json!({"display_name":"Budget Owner", "email":"budget-owner@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name":"budget-failure-agent", "version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TRIGGER fail_budget_create BEFORE INSERT ON budget_balances BEGIN SELECT RAISE(ABORT, 'injected create failure'); END;").unwrap();
        let create_body = json!({"agent_id":agent.agent_id,"amount": "10.00"});
        let failed = route(
            authenticated_json_request("/budgets", create_body.clone()),
            &state,
        );
        assert_ne!(failed.status, 200);
        assert!(list_budgets(&state, true).unwrap().budgets.is_empty());
        assert!(state
            .governance
            .lock()
            .unwrap()
            .load_budgets()
            .unwrap()
            .is_empty());
        connection
            .execute_batch("DROP TRIGGER fail_budget_create")
            .unwrap();
        let created = route(authenticated_json_request("/budgets", create_body), &state);
        assert_eq!(created.status, 200);
        let budget_id = created.body["budget"]["budget_id"].as_str().unwrap();
        let before = serde_json::to_value(list_budgets(&state, true).unwrap()).unwrap();
        connection.execute_batch("CREATE TRIGGER fail_budget_mutation BEFORE UPDATE ON budgets BEGIN SELECT RAISE(ABORT, 'injected admin failure'); END;").unwrap();
        for (path, body) in [
            (
                format!("/budgets/{budget_id}/versions"),
                json!({"expected_revision":1,"amount_limit": "20.00"}),
            ),
            (
                "/budgets/revoke".to_string(),
                json!({"budget_id":budget_id}),
            ),
        ] {
            let failed = route(authenticated_json_request(&path, body), &state);
            assert_ne!(failed.status, 200);
            assert_eq!(
                before,
                serde_json::to_value(list_budgets(&state, true).unwrap()).unwrap()
            );
            let repo = state.governance.lock().unwrap();
            assert_eq!(repo.load_budget_versions().unwrap().len(), 1);
            assert_eq!(
                repo.load_budgets().unwrap()[0].administrative_state,
                BudgetAdministrativeState::Active
            );
            assert_eq!(
                repo.load_budget_balances().unwrap()[0]
                    .remaining_amount
                    .legacy_cents_floor(),
                1000
            );
        }
        connection
            .execute_batch("DROP TRIGGER fail_budget_mutation")
            .unwrap();
        let revoked = route(
            authenticated_json_request("/budgets/revoke", json!({"budget_id":budget_id})),
            &state,
        );
        assert_eq!(revoked.status, 200);
        drop(state);
        let reloaded = ServerState::new_with_db_path(&path).unwrap();
        assert_eq!(
            list_budgets(&reloaded, true).unwrap().budgets[0].status,
            "revoked"
        );
    }

    #[test]
    fn budget_creation_uses_one_injected_snapshot_for_defaults_and_status() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-budget-create-snapshot-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let single_agent = register_agent(
            json!({
                "name": "single-snapshot-budget-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("single-budget agent should register");
        let request_now: DateTime<Utc> = "2030-01-01T00:00:00Z".parse().unwrap();

        let single = create_budget_at(
            json!({
                "agent_id": single_agent.agent_id,
                "amount": "10.00",
            })
            .to_string(),
            &state,
            request_now,
        )
        .expect("single budget should use the injected default start");
        assert_eq!(single.budget.starting_at, request_now.to_rfc3339());
        assert_eq!(single.budget.status, "active");

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_revoke_uses_public_budget_id() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-budget-revoke-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let agent = register_agent(
            json!({
                "name": "budget-revoke-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");

        let budget = create_budget(
            json!({
                "agent_id": agent.agent_id,
                "amount": "100.00",
            })
            .to_string(),
            &state,
        )
        .expect("budget should be created");
        assert!(budget.budget.budget_id.starts_with("bgt_"));

        let revoked = revoke_budget(
            json!({
                "budget_id": budget.budget.budget_id,
            })
            .to_string(),
            &state,
        )
        .expect("budget should revoke");

        assert_eq!(revoked.budget.status, "revoked");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_version_routes_preserve_logical_identity_and_historical_replay() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-budget-versions-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let agent = register_agent(
            json!({
                "name": "budget-version-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");

        let budget = create_budget(
            json!({
                "agent_id": agent.agent_id,
                "amount": "100.00",
            })
            .to_string(),
            &state,
        )
        .expect("budget should be created");
        let budget_id = budget.budget.budget_id.clone();
        assert!(budget.budget.current_version_id.starts_with("bgv_"));
        assert_eq!(budget.budget.current_revision, 1);
        let versions_path = format!("/budgets/{budget_id}/versions");
        let first_request = json!({
            "amount_limit": "200.00",
            "expected_revision": 1,
            "reason": "increase the total cap",
        });

        let first = route(
            authenticated_json_request(&versions_path, first_request.clone()),
            &state,
        );
        assert_eq!(first.status, 200);
        assert_eq!(first.body["applied_version"]["revision"], 2);
        assert_eq!(first.body["applied_version"]["predecessor_revision"], 1);
        assert!(first.body["applied_version"]["version_id"]
            .as_str()
            .unwrap()
            .starts_with("bgv_"));
        assert!(first.body["applied_version"]["predecessor_version_id"]
            .as_str()
            .unwrap()
            .starts_with("bgv_"));
        assert_eq!(first.body["current_budget"]["budget_id"], budget_id);
        assert_eq!(first.body["current_budget"]["current_revision"], 2);
        assert_eq!(
            test_amount_units(&first.body["current_budget"]["amount_limit"]),
            200000000
        );
        assert_eq!(
            test_amount_units(&first.body["current_budget"]["remaining_amount"]),
            200000000
        );
        assert_eq!(first.body["idempotent_replay"], false);
        let first_version_id = first.body["applied_version"]["version_id"].clone();

        let replay = route(
            authenticated_json_request(&versions_path, first_request.clone()),
            &state,
        );
        assert_eq!(replay.status, 200);
        assert_eq!(replay.body["idempotent_replay"], true);
        assert_eq!(
            replay.body["applied_version"]["version_id"],
            first_version_id
        );

        let second = route(
            authenticated_json_request(
                &versions_path,
                json!({
                    "amount_limit": "250.00",
                    "expected_revision": 2,
                    "reason": "second total cap",
                }),
            ),
            &state,
        );
        assert_eq!(second.status, 200);
        assert_eq!(second.body["current_budget"]["current_revision"], 3);

        let historical_replay = route(
            authenticated_json_request(&versions_path, first_request),
            &state,
        );
        assert_eq!(historical_replay.status, 200);
        assert_eq!(historical_replay.body["idempotent_replay"], true);
        assert_eq!(
            historical_replay.body["applied_version"]["version_id"],
            first_version_id
        );
        assert_eq!(historical_replay.body["applied_version"]["revision"], 2);
        assert_eq!(
            historical_replay.body["current_budget"]["current_revision"],
            3
        );
        assert_eq!(
            test_amount_units(&historical_replay.body["current_budget"]["amount_limit"]),
            250000000
        );

        let history = route(authenticated_get_request(&versions_path), &state);
        assert_eq!(history.status, 200);
        assert_eq!(history.body["current_budget"]["budget_id"], budget_id);
        let versions = history.body["versions"].as_array().unwrap();
        assert_eq!(versions.len(), 3);
        assert_eq!(versions[0]["revision"], 1);
        assert!(versions[0]["predecessor_revision"].is_null());
        assert_eq!(versions[1]["revision"], 2);
        assert_eq!(versions[2]["revision"], 3);
        assert_eq!(versions[1]["source"], BUDGET_UPDATE_SOURCE);
        assert_eq!(versions[1]["reason"], "increase the total cap");
        assert!(versions.iter().all(|version| version["actor"]
            .as_str()
            .is_some_and(|actor| actor.starts_with("usr_"))));
        assert!(versions
            .iter()
            .all(|version| version.get("remaining_amount_cents").is_none()));

        let legacy = route(
            authenticated_json_request(
                "/budgets/replace",
                json!({
                    "budget_id": budget.budget.budget_id,
                    "amount": "300.00",
                }),
            ),
            &state,
        );
        assert_ne!(legacy.status, 200);
        assert!(legacy.body["error"]
            .as_str()
            .unwrap()
            .contains("no route for POST /budgets/replace"));

        let persisted_budgets = state.governance.lock().unwrap().load_budgets().unwrap();
        assert_eq!(persisted_budgets.len(), 1);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_history_projects_legacy_internal_user_actors_after_restart() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-budget-legacy-actor-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Legacy Budget Owner",
                "email": "legacy-budget-owner@example.com",
            })
            .to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name": "legacy-budget-actor-agent", "version": "v1"}).to_string(),
            &state,
        )
        .unwrap();
        let user = authenticated_user_context(&state).unwrap();
        let expected_actor = format!("usr_{}", user.user_id.public_suffix());
        let agent_id = resolve_agent_id_for_user(&agent.agent_id, &user, &state).unwrap();
        let now = Utc::now();
        let created = state
            .budgets
            .lock()
            .unwrap()
            .create_single_budget_with_provenance(
                CreateSingleBudgetRequest {
                    agent_id,
                    amount_limit: Amount::from_legacy_cents(10_000).unwrap(),
                    currency: Currency::Usd,
                    period: TimePeriod::new(now - Duration::hours(1), None).unwrap(),
                },
                BudgetVersionProvenance::new(user.user_id.to_string(), "hubu-api:create-budget"),
            )
            .unwrap();

        let budget_id = public_budget_id(&created.budget.id);
        let raw_actor = user.user_id.to_string();
        drop(state);

        let reloaded =
            ServerState::new_with_db_path(&path).expect("persisted state should reload cleanly");
        let history = route(
            authenticated_get_request(&format!("/budgets/{budget_id}/versions")),
            &reloaded,
        );
        assert_eq!(history.status, 200);
        assert_eq!(history.body["versions"][0]["actor"], expected_actor);
        assert!(!history.body.to_string().contains(&raw_actor));

        drop(reloaded);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_version_routes_return_typed_revoked_and_expired_errors() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-budget-version-lifecycle-errors-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Budget Lifecycle Owner",
                "email": "budget-lifecycle-owner@example.com",
            })
            .to_string(),
            &state,
        )
        .unwrap();
        let revoked_agent = register_agent(
            json!({"name": "revoked-budget-agent", "version": "v1"}).to_string(),
            &state,
        )
        .unwrap();
        let expired_agent = register_agent(
            json!({"name": "expired-budget-agent", "version": "v1"}).to_string(),
            &state,
        )
        .unwrap();

        let revoked = create_budget(
            json!({"agent_id": revoked_agent.agent_id, "amount": "100.00"}).to_string(),
            &state,
        )
        .unwrap();
        revoke_budget(
            json!({"budget_id": revoked.budget.budget_id.clone()}).to_string(),
            &state,
        )
        .unwrap();
        let revoked_response = route(
            authenticated_json_request(
                &format!("/budgets/{}/versions", revoked.budget.budget_id),
                json!({"amount_limit": "120.00", "expected_revision": 1}),
            ),
            &state,
        );
        assert_eq!(revoked_response.status, 409);
        assert_eq!(revoked_response.body["error_code"], "budget_revoked");

        let expired = create_budget_at(
            json!({
                "agent_id": expired_agent.agent_id,
                "amount": "100.00",
                "starting_at": "2000-01-01T00:00:00Z",
                "ending_before": "2000-01-02T00:00:00Z",
            })
            .to_string(),
            &state,
            "2000-01-01T00:00:00Z".parse().unwrap(),
        )
        .unwrap();
        let expired_response = route(
            authenticated_json_request(
                &format!("/budgets/{}/versions", expired.budget.budget_id),
                json!({"amount_limit": "120.00", "expected_revision": 1}),
            ),
            &state,
        );
        assert_eq!(expired_response.status, 409);
        assert_eq!(expired_response.body["error_code"], "budget_expired");

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_update_reconciles_expired_frozen_usage_before_floor_validation() {
        let lease_config = LeaseConfig {
            authorization_ttl_seconds: 1,
            ..LeaseConfig::default()
        };
        let (path, state, _agent, authorization) = setup_executor_authorization_with_lease_config(
            "budget-update-expired-hold-floor",
            lease_config,
        );
        let expiration: DateTime<Utc> = authorization
            .authorization_expires_at
            .as_deref()
            .unwrap()
            .parse()
            .unwrap();
        let budget_id = authorization
            .budget_hold
            .as_ref()
            .unwrap()
            .budget_id
            .clone();

        let updated = update_budget_limit_at(
            &budget_id,
            json!({
                "amount_limit": "0.01",
                "expected_revision": 1,
                "reason": "expired hold no longer commits capacity",
            })
            .to_string(),
            &state,
            expiration + Duration::nanoseconds(1),
        )
        .expect("expired frozen usage should be reconciled before the floor check");
        assert_eq!(updated.current_budget.current_revision, 2);
        assert_eq!(updated.current_budget.frozen_amount.whole_cents(), 0);
        assert_eq!(updated.current_budget.remaining_amount.whole_cents(), 1);
        let persisted_holds = state
            .governance
            .lock()
            .unwrap()
            .load_budget_holds()
            .unwrap();
        assert_eq!(persisted_holds.len(), 1);
        assert!(matches!(
            persisted_holds[0].status,
            BudgetHoldStatus::Expired
        ));

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_version_route_returns_typed_conflict_floor_and_ownership_errors() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-budget-version-errors-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "username": "budget-owner",
                "display_name": "Budget Owner",
                "email": "budget-owner@example.com",
            })
            .to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name": "budget-error-agent", "version": "v1"}).to_string(),
            &state,
        )
        .unwrap();
        add_policy(json!({"daily_limit": "200.00"}).to_string(), &state).unwrap();
        let budget = create_budget(
            json!({"agent_id": agent.agent_id, "amount": "100.00"}).to_string(),
            &state,
        )
        .unwrap();
        let versions_path = format!("/budgets/{}/versions", budget.budget.budget_id);
        spend(
            json!({
                "operation_key": "budget-floor-spend",
                "account_id": agent.account_id,
                "amount": "40.00",
                "reason": "committed usage",
                "merchant": "Acme Cafe",
            })
            .to_string(),
            &state,
        )
        .unwrap();

        let invalid_amount = route(
            authenticated_json_request(
                &versions_path,
                json!({"amount_limit": "0.00", "expected_revision": 1}),
            ),
            &state,
        );
        assert_eq!(invalid_amount.status, 400);
        assert_eq!(
            invalid_amount.body["error_code"],
            "budget_update_invalid_amount"
        );

        let invalid_revision = route(
            authenticated_json_request(
                &versions_path,
                json!({"amount_limit": "120.00", "expected_revision": -1}),
            ),
            &state,
        );
        assert_eq!(invalid_revision.status, 400);
        assert_eq!(
            invalid_revision.body["error_code"],
            "budget_update_invalid_revision"
        );

        let invalid_shape = route(
            authenticated_json_request(
                &versions_path,
                json!({
                    "amount_limit": "120.00",
                    "expected_revision": 1,
                    "unexpected": true,
                }),
            ),
            &state,
        );
        assert_eq!(invalid_shape.status, 400);
        assert_eq!(
            invalid_shape.body["error_code"],
            "budget_update_invalid_amount"
        );

        let below_floor = route(
            authenticated_json_request(
                &versions_path,
                json!({"amount_limit": "39.99", "expected_revision": 1}),
            ),
            &state,
        );
        assert_eq!(below_floor.status, 422);
        assert_eq!(
            below_floor.body["error_code"],
            "budget_limit_below_committed"
        );
        assert_eq!(below_floor.body["details"]["requested_amount"], "39.99");
        assert_eq!(below_floor.body["details"]["committed_amount"], "40.00");

        let updated = route(
            authenticated_json_request(
                &versions_path,
                json!({"amount_limit": "120.00", "expected_revision": 1}),
            ),
            &state,
        );
        assert_eq!(updated.status, 200);
        assert_eq!(
            test_amount_units(&updated.body["current_budget"]["consumed_amount"]),
            40000000
        );
        assert_eq!(
            test_amount_units(&updated.body["current_budget"]["remaining_amount"]),
            80000000
        );

        let conflict = route(
            authenticated_json_request(
                &versions_path,
                json!({
                    "amount_limit": "130.00",
                    "expected_revision": 1,
                    "reason": "different stale intent",
                }),
            ),
            &state,
        );
        assert_eq!(conflict.status, 409);
        assert_eq!(conflict.body["error_code"], "budget_revision_conflict");
        assert_eq!(conflict.body["details"]["expected_revision"], 1);
        assert_eq!(conflict.body["details"]["current_revision"], 2);
        assert_eq!(
            conflict.body["retry_guidance"]["action"],
            "refresh_budget_history"
        );

        init(
            json!({
                "username": "other-owner",
                "display_name": "Other Owner",
                "email": "other-owner@example.com",
            })
            .to_string(),
            &state,
        )
        .unwrap();
        let not_owned = route(authenticated_get_request(&versions_path), &state);
        let unknown = route(
            authenticated_get_request("/budgets/bgt_000000000000/versions"),
            &state,
        );
        let malformed = route(
            authenticated_get_request("/budgets/bgt_............/versions"),
            &state,
        );
        assert_eq!(not_owned.status, 404);
        assert_eq!(not_owned.body, unknown.body);
        assert_eq!(malformed.status, 404);
        assert_eq!(malformed.body, unknown.body);
        assert_eq!(not_owned.body["error_code"], "budget_not_found");

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_version_error_mapping_is_typed_and_redacts_storage_failures() {
        use hubu_core::storage::StorageError;

        let typed = anyhow::Error::new(BudgetVersionHttpError::Update(
            BudgetLimitUpdateError::Append(BudgetUpdateError::BudgetRevoked),
        ));
        let response = budget_version_error_response(&typed).unwrap();
        assert_eq!(response.status, 409);
        assert_eq!(response.body["error_code"], "budget_revoked");

        let lookalike = anyhow!("revoked budget cannot be updated");
        assert!(budget_version_error_response(&lookalike).is_none());

        let storage = anyhow::Error::new(BudgetVersionHttpError::Update(
            BudgetLimitUpdateError::Append(BudgetUpdateError::Storage(StorageError::InvalidData(
                "secret database detail".to_string(),
            ))),
        ));
        let response = budget_version_error_response(&storage).unwrap();
        assert_eq!(response.status, 500);
        assert_eq!(response.body["error_code"], "budget_update_storage_error");
        assert!(!response.body.to_string().contains("secret database detail"));
        assert_eq!(response.body["retry_guidance"]["action"], "retry_exactly");
    }

    #[test]
    fn budget_version_path_parser_accepts_only_the_exact_dynamic_shape() {
        assert_eq!(
            budget_versions_public_id("/budgets/bgt_0123456789ab/versions"),
            Some("bgt_0123456789ab")
        );
        for invalid in [
            "/budgets//versions",
            "/budgets/bgt_0123456789ab/versions/",
            "/budgets/bgt_0123456789ab/versions/extra",
            "/budgets/replace",
            "/budgets/series",
            "/budgets",
        ] {
            assert_eq!(budget_versions_public_id(invalid), None, "{invalid}");
        }
        for valid in ["bgt_0123456789ab", "bgt_abcdefghjkmn"] {
            assert!(is_valid_public_budget_id(valid), "{valid}");
        }
        for invalid in [
            "bgt_0123456789AB",
            "bgt_0123456789ai",
            "bgt_0123456789ab%2fextra",
            "bgt_../../secret",
            "0123456789ab",
        ] {
            assert!(!is_valid_public_budget_id(invalid), "{invalid}");
        }
    }

    #[test]
    fn budget_list_hides_revoked_budgets_unless_all_is_requested() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-budget-list-active-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let agent = register_agent(
            json!({
                "name": "budget-list-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");

        let budget = create_budget(
            json!({
                "agent_id": agent.agent_id,
                "amount": "100.00",
            })
            .to_string(),
            &state,
        )
        .expect("budget should be created");
        revoke_budget(
            json!({
                "budget_id": budget.budget.budget_id,
            })
            .to_string(),
            &state,
        )
        .expect("budget should revoke");

        let active_only = route(authenticated_get_request("/budgets"), &state);
        assert_eq!(active_only.status, 200);
        assert_eq!(
            active_only.body["budgets"]
                .as_array()
                .expect("budgets should be an array")
                .len(),
            0
        );

        let with_history = route(authenticated_get_request("/budgets?all=true"), &state);
        assert_eq!(with_history.status, 200);
        let budgets = with_history.body["budgets"]
            .as_array()
            .expect("budgets should be an array");
        assert_eq!(budgets.len(), 1);
        assert_eq!(budgets[0]["status"], "revoked");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_list_projects_all_five_states_at_one_fixed_instant() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-budget-list-lifecycle-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .unwrap();
        let user = authenticated_user_context(&state).unwrap();
        let now = Utc::now();
        let mut agent_ids = Vec::new();
        for index in 0..5 {
            let registered = register_agent(
                json!({
                    "name": format!("lifecycle-agent-{index}"),
                    "version": "v1",
                })
                .to_string(),
                &state,
            )
            .unwrap();
            agent_ids.push(resolve_agent_id_for_user(&registered.agent_id, &user, &state).unwrap());
        }

        let cases = [
            (
                now + Duration::hours(1),
                now + Duration::hours(2),
                false,
                false,
            ),
            (
                now - Duration::hours(1),
                now + Duration::hours(1),
                false,
                false,
            ),
            (
                now - Duration::hours(1),
                now + Duration::hours(1),
                true,
                false,
            ),
            (now - Duration::hours(2), now, false, false),
            (
                now - Duration::hours(1),
                now + Duration::hours(1),
                false,
                true,
            ),
        ];
        let mut snapshots = Vec::new();
        let mut seed = BudgetManager::new().with_repository(Arc::clone(&state.governance));
        for (agent_id, (starting_at, ending_before, exhausted, revoked)) in
            agent_ids.into_iter().zip(cases)
        {
            let created = seed
                .create_single_budget_with_provenance(
                    CreateSingleBudgetRequest {
                        agent_id,
                        amount_limit: Amount::from_legacy_cents(1_000).unwrap(),
                        currency: Currency::Usd,
                        period: TimePeriod::new(starting_at, Some(ending_before)).unwrap(),
                    },
                    BudgetVersionProvenance::new(user.user_id.to_string(), "test:api-lifecycle"),
                )
                .unwrap();
            let mut snapshot = BudgetWithBalance {
                budget: created.budget,
                version: created.version,
                balance: created.balance,
            };
            if exhausted {
                snapshot.balance.consumed_amount = Amount::from_legacy_cents(1_000).unwrap();
                snapshot.balance.remaining_amount = Amount::ZERO;
            }
            if revoked {
                snapshot.budget.administrative_state = BudgetAdministrativeState::Revoked;
                snapshot.budget.updated_at = now;
            }
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute("UPDATE budget_balances SET consumed_amount = ?2 * 10000, remaining_amount = ?3 * 10000 WHERE budget_id = ?1", rusqlite::params![snapshot.budget.id.to_string(), snapshot.balance.consumed_amount.legacy_cents_ceil(), snapshot.balance.remaining_amount.legacy_cents_floor()]).unwrap();
            if revoked {
                conn.execute("UPDATE budgets SET administrative_state = 'revoked', updated_at = ?2 WHERE id = ?1", rusqlite::params![snapshot.budget.id.to_string(), now.to_rfc3339()]).unwrap();
            }
            snapshots.push(snapshot);
        }
        *state.budgets.lock().unwrap() = BudgetManager::from_records(
            snapshots
                .iter()
                .map(|snapshot| snapshot.budget.clone())
                .collect(),
            snapshots
                .iter()
                .map(|snapshot| snapshot.version.clone())
                .collect(),
            snapshots
                .iter()
                .map(|snapshot| snapshot.balance.clone())
                .collect(),
            vec![],
        )
        .unwrap();

        let default = list_budgets_at(&state, &ReadScope::Owner, false, now).unwrap();
        let mut default_states = default
            .budgets
            .iter()
            .map(|budget| budget.status.as_str())
            .collect::<Vec<_>>();
        default_states.sort_unstable();
        assert_eq!(default_states, ["active", "exhausted", "scheduled"]);

        let all = list_budgets_at(&state, &ReadScope::Owner, true, now).unwrap();
        let mut all_states = all
            .budgets
            .iter()
            .map(|budget| budget.status.as_str())
            .collect::<Vec<_>>();
        all_states.sort_unstable();
        assert_eq!(
            all_states,
            ["active", "exhausted", "expired", "revoked", "scheduled"]
        );

        let default_http = route(authenticated_get_request("/budgets"), &state);
        assert_eq!(default_http.status, 200);
        assert_eq!(default_http.body["budgets"].as_array().unwrap().len(), 3);
        let all_http = route(authenticated_get_request("/budgets?all=true"), &state);
        assert_eq!(all_http.status, 200);
        assert_eq!(all_http.body["budgets"].as_array().unwrap().len(), 5);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn budget_creation_warns_when_advisory_spending_target_is_exceeded() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-agent-budget-hierarchy-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let agent = register_agent(
            json!({
                "name": "target-warning-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");

        let target = set_test_spending_target(&state, 1_000);

        let budget = create_budget(
            json!({
                "agent_id": agent.agent_id,
                "amount": "20.00",
            })
            .to_string(),
            &state,
        )
        .expect("advisory target should not block budget creation");

        assert_eq!(budget.budget.amount_limit.whole_cents(), 2_000);
        assert_eq!(budget.spending_target_warnings.len(), 1);
        let warning = &budget.spending_target_warnings[0];
        assert_eq!(warning.target_id, target.target_id);
        assert_eq!(warning.target_amount.whole_cents(), 1_000);
        assert_eq!(warning.allocated_amount.whole_cents(), 2_000);
        assert_eq!(warning.exceeded_by.whole_cents(), 1_000);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spending_target_reports_existing_agent_budget_allocations() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-user-budget-hierarchy-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let agent = register_agent(
            json!({
                "name": "existing-budget-target-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");

        create_budget(
            json!({
                "agent_id": agent.agent_id,
                "amount": "20.00",
            })
            .to_string(),
            &state,
        )
        .expect("agent budget should be created without a spending target");

        let target = set_test_spending_target(&state, 1_000);

        assert_eq!(target.target_amount.whole_cents(), 1_000);
        assert_eq!(target.allocated_amount.whole_cents(), 2_000);
        assert_eq!(target.exceeded_by.whole_cents(), 1_000);
        assert!(target.is_exceeded);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spending_target_uses_maximum_concurrent_not_cumulative_allocations() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-concurrent-target-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let first_agent = register_agent(
            json!({
                "name": "first-adjacent-budget-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("first agent should register");
        let second_agent = register_agent(
            json!({
                "name": "second-adjacent-budget-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("second agent should register");
        let boundary = Utc::now() + Duration::hours(1);
        create_budget(
            json!({
                "agent_id": first_agent.agent_id,
                "amount": "20.00",
                "ending_before": boundary.to_rfc3339(),
            })
            .to_string(),
            &state,
        )
        .expect("first budget should create");
        create_budget(
            json!({
                "agent_id": second_agent.agent_id,
                "amount": "20.00",
                "starting_at": boundary.to_rfc3339(),
                "ending_before": (boundary + Duration::hours(1)).to_rfc3339(),
            })
            .to_string(),
            &state,
        )
        .expect("adjacent budget should create");

        let target = set_test_spending_target(&state, 2_500);

        assert_eq!(target.allocated_amount.whole_cents(), 2_000);
        assert_eq!(target.exceeded_by.whole_cents(), 0);
        assert!(!target.is_exceeded);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spending_target_is_advisory_and_survives_restart() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-spending-target-restart-{}.sqlite",
            UserId::new()
        ));
        {
            let state =
                ServerState::new_with_db_path(&path).expect("server state should initialize");
            init(
                json!({
                    "display_name": "Alice Example",
                    "email": "alice@example.com",
                })
                .to_string(),
                &state,
            )
            .expect("init should create an explicit user");
            let agent = register_agent(
                json!({
                    "name": "advisory-target-agent",
                    "version": "v1",
                })
                .to_string(),
                &state,
            )
            .expect("agent should register");
            add_policy(
                json!({
                    "agent_id": agent.agent_id,
                    "daily_limit": "20.00",
                })
                .to_string(),
                &state,
            )
            .expect("policy should be added");

            set_test_spending_target(&state, 1_000);
            create_test_agent_budget(&state, &agent.agent_id, 2_000);
            let spend = spend(
                json!({
                    "operation_key": "advisory-target-job",
                    "account_id": agent.account_id,
                    "amount": "15.00",
                    "reason": "spend above advisory target",
                    "merchant": "Acme Cafe",
                })
                .to_string(),
                &state,
            )
            .expect("spending target should not block spend");
            assert_eq!(spend.decision, "allow");
            assert_eq!(
                spend
                    .budget_hold
                    .expect("spend should settle its agent budget")
                    .consumed_amount
                    .whole_cents(),
                1_500
            );
        }

        let restarted =
            ServerState::new_with_db_path(&path).expect("server state should reload from storage");
        let targets =
            list_spending_targets(&restarted, true).expect("spending targets should list");
        assert_eq!(targets.targets.len(), 1);
        assert_eq!(targets.targets[0].status, "active");
        assert_eq!(targets.targets[0].allocated_amount.whole_cents(), 2_000);
        assert_eq!(targets.targets[0].exceeded_by.whole_cents(), 1_000);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spend_can_use_registered_account_id_as_financial_anchor() {
        let path = std::env::temp_dir().join(format!("hubu-api-account-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": "account-spend-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register under initialized user");

        add_policy(
            json!({
                "daily_limit": "50.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should be added under initialized user");

        create_test_agent_budget(&state, &agent.agent_id, 10_000);

        let request = json!({
            "operation_key": "account-spend-job-1",
            "account_id": agent.account_id,
            "amount": "25.00",
            "reason": "account anchored purchase",
            "merchant": "Acme Cafe",
        });
        let spend_response = spend(request.to_string(), &state)
            .expect("spend should be approved and paid from account");

        assert_eq!(spend_response.account_id, agent.account_id);
        assert_eq!(spend_response.agent_id, agent.agent_id);
        assert_eq!(spend_response.operation_key, "account-spend-job-1");
        let payment = spend_response.payment.expect("allowed spend should pay");
        assert_eq!(payment.account_id, agent.account_id);
        assert_eq!(payment.owner_user_id, user.user_id);
        let retry = spend(request.to_string(), &state)
            .expect("same direct spend operation should return its prior result");
        assert_eq!(retry.operation_key, "account-spend-job-1");
        assert_eq!(
            retry
                .payment
                .expect("retry should return payment")
                .payment_id,
            payment.payment_id
        );
        assert_eq!(
            retry
                .budget_hold
                .expect("retry should return settled hold")
                .consumed_amount
                .whole_cents(),
            2_500
        );
        assert_eq!(
            list_ledger(&state, &ReadScope::Owner)
                .expect("ledger should list")
                .transactions
                .len(),
            1
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn authorize_spend_freezes_budget_without_payment_or_ledger() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-authorize-spend-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let _user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": "logo-design-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register under initialized user");

        add_policy(
            json!({
                "agent_id": agent.agent_id,
                "daily_limit": "5.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should allow the logo budget");

        create_test_agent_budget(&state, &agent.agent_id, 500);

        let authorization = authorize_spend(
            json!({
                "operation_key": "logo-design-job-1",
                "account_id": agent.account_id,
                "amount": "5.00",
                "reason": "Generate Project Hubu logo",
                "merchant": "hubu-model-proxy",
            })
            .to_string(),
            &state,
        )
        .expect("spend should authorize");

        assert_eq!(authorization.decision, "allow");
        assert_eq!(authorization.operation_key, "logo-design-job-1");
        assert_eq!(
            authorization.task_id.as_deref(),
            Some("Generate Project Hubu logo")
        );
        assert_eq!(authorization.reason, "Generate Project Hubu logo");
        assert!(authorization.auth_token_id.is_some());
        assert!(authorization.payment.is_none());

        let replay = authorize_spend(
            json!({
                "operation_key": "logo-design-job-1",
                "account_id": agent.account_id,
                "amount": "5.00",
                "reason": "Generate Project Hubu logo",
                "merchant": "hubu-model-proxy",
            })
            .to_string(),
            &state,
        )
        .expect("legacy missing task_id retry should replay");
        assert!(replay.idempotent_replay);
        assert_eq!(replay.decision_id, authorization.decision_id);
        assert_eq!(replay.task_id, authorization.task_id);
        assert_eq!(replay.reason, authorization.reason);

        let budget_hold = authorization
            .budget_hold
            .expect("allowed authorization should reserve budget");
        assert_eq!(budget_hold.status, "frozen");
        assert_eq!(budget_hold.amount.whole_cents(), 500);
        assert_eq!(budget_hold.consumed_amount.whole_cents(), 0);
        assert_eq!(budget_hold.frozen_amount.whole_cents(), 500);
        assert_eq!(budget_hold.remaining_amount.whole_cents(), 0);

        let ledger = list_ledger(&state, &ReadScope::Owner).expect("ledger should list");
        assert!(ledger.transactions.is_empty());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spend_executor_guidance_defines_external_work_boundary() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-executor-guidance-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");

        for path in [
            "/spend/executor/guidance",
            "/.well-known/hubu-spend-executor.json",
        ] {
            let response = route(public_request("GET", path), &state);

            assert_eq!(response.status, 200);
            assert_eq!(response.body["protocol_version"], "hubu-spend-executor-v5");
            assert_eq!(
                response.body["supported_protocol_versions"],
                json!(["hubu-spend-executor-v5"])
            );
            assert_eq!(response.body["amounts"]["accounting_scale"], 6);
            assert!(response.body["role_boundary"]["hubu"]
                .as_array()
                .expect("hubu role list should be an array")
                .iter()
                .any(|item| item == "exclusively claim executor spend authorization"));
            assert!(response.body["role_boundary"]["executor"]
                .as_array()
                .expect("executor role list should be an array")
                .iter()
                .any(|item| item == "hold vendor credentials outside Hubu"));
            assert!(response.body["claim_request"]["required"]
                .as_array()
                .expect("required fields should be an array")
                .iter()
                .any(|item| item == "account_id"));
            assert!(!response.body["claim_request"]["required"]
                .as_array()
                .expect("required fields should be an array")
                .iter()
                .any(|item| item == "operation_key"));
            assert_eq!(
                response.body["claim_request"]["rejected"],
                json!(["operation_key", "agent_id"])
            );
            assert!(response.body["authorization_request"]["required"]
                .as_array()
                .expect("authorization required fields should be an array")
                .iter()
                .any(|item| item == "operation_key"));
            assert_eq!(response.body["release_request"]["identity"], "claim_id");
            assert_eq!(response.body["settle_request"]["identity"], "claim_id");
            assert!(response.body["settle_request"]["required"]
                .as_array()
                .expect("settlement fields should be an array")
                .iter()
                .any(|item| item == "receipt.actual_vendor_cost.amount"));
            assert_eq!(
                response.body["operation_key_policy"]["namespace"],
                json!(["agent_id", "operation_key"])
            );
            assert_eq!(
                response.body["lease"]["lease_profiles"]["default"]["claim_ttl_seconds"],
                900
            );
            assert!(response.body["scope_rules"]
                .as_array()
                .expect("scope rules should be an array")
                .iter()
                .any(|item| item == "Hubu resolves task_id and reason from the authorization snapshot for executor and reconciliation evidence; a supplied executor task_id is only a compatibility assertion and must match"));
            assert_eq!(
                response.body["routes"]["reconciliation_queue"],
                "GET /spend/executor/reconciliation"
            );
            assert_eq!(
                response.body["routes"]["resolve"],
                "POST /spend/executor/resolve"
            );
            assert_eq!(
                response.body["routes"]["reconcile_vendor_billed"],
                "POST /spend/executor/settle"
            );
            assert!(response.body["reconciliation_request"]["required"]
                .as_array()
                .expect("reconciliation fields should be an array")
                .iter()
                .any(|item| item == "evidence"));
        }

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn token_only_resolution_returns_authoritative_snapshot_without_claiming() {
        let fixture: ExecutorSpendResolveHttpRequest = serde_json::from_str(include_str!(
            "../../../fixtures/hubu-executor-resolve-v4.2.json"
        ))
        .unwrap();
        assert_eq!(
            fixture.spend_auth_token_id,
            "00000000-0000-4000-8000-000000000123"
        );
        let (path, state, agent, authorization) = setup_executor_authorization_with_identity(
            "token-only-resolve",
            Some(json!("linear:HUB-72")),
            "Generate the approved image",
        );
        let token = authorization.auth_token_id.clone().unwrap();
        let body = json!({"spend_auth_token_id": token}).to_string();

        let first = resolve_executor_spend(body.clone(), &state).unwrap();
        let second = resolve_executor_spend(body, &state).unwrap();
        assert!(
            serde_json::to_value(&first)
                .unwrap()
                .get("operation_key")
                .is_none(),
            "executor responses never carry the private operation key"
        );
        assert_eq!(first.decision_id, authorization.decision_id);
        assert_eq!(first.account_id, agent.account_id);
        assert_eq!(first.agent_id, agent.agent_id);
        assert_eq!(first.amount_cents, 500);
        assert_eq!(first.currency, "usd");
        assert_eq!(first.task_id.as_deref(), Some("linear:HUB-72"));
        assert_eq!(first.reason, "Generate the approved image");
        assert_eq!(first.lease_profile, "default");
        assert_eq!(first.status, "available");
        assert_eq!(first.budget_hold.status, "frozen");
        assert_eq!(second.decision_id, first.decision_id);

        let claim = claim_executor_spend(
            json!({
                "spend_auth_token_id": first.spend_auth_token_id,
                "account_id": first.account_id,
                "amount":first.amount,"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "merchant": first.merchant
            })
            .to_string(),
            &state,
        )
        .expect("read-only resolution must leave the token claimable");
        assert_eq!(claim.status, "claimed");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn legacy_amount_requests_are_rejected_and_responses_have_no_deprecation_header() {
        assert!(
            serde_json::from_value::<CreateBudgetHttpRequest>(json!({"amount_cents":500})).is_err()
        );
        assert!(serde_json::from_value::<CreateBudgetHttpRequest>(
            json!({"amount":"5.00","amount_cents":500})
        )
        .is_err());
        assert!(serde_json::from_value::<SetSpendingTargetHttpRequest>(
            json!({"amount_cents":500})
        )
        .is_err());
        assert!(
            serde_json::from_value::<AddPolicyHttpRequest>(json!({"daily_limit_cents":500}))
                .is_err()
        );
        let mut wire = Vec::new();
        write_response(
            &mut wire,
            HttpResponse {
                status: 200,
                body: json!({"ok":true}),
            },
        )
        .unwrap();
        assert!(!String::from_utf8(wire).unwrap().contains("Deprecation"));
    }

    #[test]
    fn exact_decimal_amounts_round_trip_without_cent_projections() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-exact-amounts-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({"display_name": "Alice Example", "email": "alice@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name": "exact-amounts-agent", "version": "v1"}).to_string(),
            &state,
        )
        .unwrap();
        add_policy(
            json!({"agent_id": agent.agent_id, "daily_limit": "5.00"}).to_string(),
            &state,
        )
        .unwrap();

        let created = create_budget(
            json!({"agent_id": agent.agent_id, "amount": "0.015"}).to_string(),
            &state,
        )
        .unwrap();
        let budget = serde_json::to_value(&created).unwrap()["budget"].clone();
        assert_eq!(
            budget["amount_limit"],
            json!({"units": "15000", "scale": 6, "currency": "usd", "display": "0.015"})
        );
        assert_eq!(
            test_amount_units(&budget["amount_limit"]),
            15000,
            "limits are exact"
        );

        let authorization = authorize_spend(
            json!({
                "operation_key": "exact-amounts",
                "account_id": agent.account_id,
                "amount": "0.005",
                "reason": "sub-cent call",
                "merchant": "gongbu.image",
            })
            .to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(authorization.decision, "allow");
        let hold = serde_json::to_value(&authorization).unwrap()["budget_hold"].clone();
        assert_eq!(hold["amount"]["units"], "5000");
        assert_eq!(hold["amount"]["display"], "0.005");
        assert!(hold.get("amount_cents").is_none());
        assert_eq!(
            test_amount_units(&hold["frozen_amount"]),
            5000,
            "frozen is exact"
        );
        assert_eq!(hold["remaining_amount"]["units"], "10000");
        assert_eq!(
            test_amount_units(&hold["remaining_amount"]),
            10000,
            "remaining is exact"
        );

        let budget_id = budget["budget_id"].as_str().unwrap().to_string();
        let updated = update_budget_limit_at(
            &budget_id,
            json!({"amount_limit": "0.0051", "expected_revision": 1}).to_string(),
            &state,
            Utc::now(),
        )
        .unwrap();
        let updated = serde_json::to_value(&updated).unwrap();
        assert_eq!(updated["applied_version"]["amount_limit"]["units"], "5100");
        assert!(update_budget_limit_at(
            &budget_id,
            json!({"amount_limit": "1", "amount_limit_cents": 100, "expected_revision": 2})
                .to_string(),
            &state,
            Utc::now(),
        )
        .is_err());

        let error = create_budget(
            json!({"agent_id": agent.agent_id, "amount": "1", "amount_cents": 100}).to_string(),
            &state,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown field"), "{error}");
        let target = set_spending_target(json!({"amount": "0.25"}).to_string(), &state).unwrap();
        let target = serde_json::to_value(&target).unwrap();
        assert_eq!(target["target"]["target_amount"]["display"], "0.25");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn refused_wallet_payments_return_their_reservation() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-wallet-refusal-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({"display_name": "Alice Example", "email": "alice@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name": "wallet-refusal-agent", "version": "v1"}).to_string(),
            &state,
        )
        .unwrap();
        add_policy(
            json!({"agent_id": agent.agent_id, "daily_limit": "5.00"}).to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &agent.agent_id, 500);
        create_budget(
            json!({"agent_id": agent.agent_id, "amount": "5", "currency": "usdc"}).to_string(),
            &state,
        )
        .unwrap();
        let frozen = |currency: Currency| {
            let agent_id = resolve_agent_id_for_user(
                &agent.agent_id,
                &authenticated_user_context(&state).unwrap(),
                &state,
            )
            .unwrap();
            state
                .budgets
                .lock()
                .unwrap()
                .get_budgets_by_agent_id(&agent_id)
                .into_iter()
                .find(|budget| budget.budget.currency == currency)
                .unwrap()
                .balance
                .frozen_amount
        };
        for (operation_key, amount, currency, expected) in [
            (
                "sub-cent-wallet",
                "0.005",
                "usd",
                "cannot pay a sub-cent authorization",
            ),
            ("usdc-wallet", "1", "usdc", "usdc"),
        ] {
            let error = spend(
                json!({
                    "operation_key": operation_key,
                    "account_id": agent.account_id,
                    "amount": amount,
                    "currency": currency,
                    "reason": "wallet refusal",
                    "merchant": "gongbu.image",
                })
                .to_string(),
                &state,
            )
            .unwrap_err();
            assert!(
                error.to_string().to_ascii_lowercase().contains(expected),
                "{operation_key}: {error}"
            );
        }
        // No money moved, and neither reservation stays frozen until expiry.
        assert_eq!(frozen(Currency::Usd), Amount::ZERO);
        assert_eq!(frozen(Currency::Usdc), Amount::ZERO);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn usdc_budgets_authorize_claim_and_settle_through_the_executor_flow() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-usdc-executor-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({"display_name": "Alice Example", "email": "alice@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name": "usdc-executor-agent", "version": "v1"}).to_string(),
            &state,
        )
        .unwrap();
        add_policy(
            json!({"agent_id": agent.agent_id, "daily_limit": "5.00"}).to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &agent.agent_id, 500);
        let authorize = |operation_key: &str| {
            authorize_spend(
                json!({
                    "operation_key": operation_key,
                    "account_id": agent.account_id,
                    // An x402 maxAmountRequired of 5000 atomic USDC units.
                    "amount": "0.005",
                    "currency": "usdc",
                    "reason": "x402 call",
                    "merchant": "gongbu.image",
                })
                .to_string(),
                &state,
            )
            .unwrap()
        };

        // Only a USD budget exists: USDC spend never falls back to it.
        let denied = authorize("usdc-without-budget");
        assert_eq!(denied.decision, "deny");
        assert!(
            denied
                .reasons
                .iter()
                .any(|reason| reason == "no active USDC budget found for agent"),
            "{:?}",
            denied.reasons
        );

        let usdc_budget = create_budget(
            json!({"agent_id": agent.agent_id, "amount": "5.00", "currency": "usdc"}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&usdc_budget).unwrap()["budget"]["currency"],
            "usdc"
        );
        let authorization = authorize("usdc-call");
        assert_eq!(authorization.decision, "allow");
        let token = authorization.auth_token_id.clone().unwrap();
        // The hold is exactly 0.005 USDC, not a rounded cent.
        let hold = state
            .budgets
            .lock()
            .unwrap()
            .get_budget_hold_by_spend_decision(&authorization.decision_id.parse().unwrap())
            .unwrap();
        assert_eq!(hold.amount, "0.005".parse::<Amount>().unwrap());
        assert_eq!(hold.currency, Currency::Usdc);
        let owner = authenticated_user_context(&state).unwrap().user_id;
        let captured = state
            .governance
            .lock()
            .unwrap()
            .lifecycle_snapshot(&owner, None)
            .unwrap();
        let admission = captured
            .events
            .into_iter()
            .map(|e| serde_json::to_value(e.event).unwrap())
            .find(|event| {
                event["correlation"]["decision_id"] == authorization.decision_id
                    && event["fact"]["kind"] == "automated_admission"
            })
            .unwrap();
        assert_eq!(
            admission["requested_amount"]["value"],
            json!({"amount":{"units":"5000","scale":6},"currency":"usdc"})
        );
        assert_eq!(
            admission["explanation"]["budget"]["value"]["available"]["value"]["currency"],
            "usdc"
        );
        assert_eq!(
            admission["explanation"]["budget"]["value"]["available"]["value"]["amount"]["units"],
            "5000000"
        );
        for (body, expected) in [
            (
                json!({"account_id": agent.account_id, "amount": "0.005", "amount_cents": 1,
                    "currency": "usdc", "reason": "both", "operation_key": "both", "merchant": "gongbu.image"}),
                "unknown field",
            ),
            (
                json!({"account_id": agent.account_id, "currency": "usdc", "reason": "neither", "operation_key": "neither",
                    "merchant": "gongbu.image"}),
                "spend requires `amount`",
            ),
            (
                json!({"account_id": agent.account_id, "amount": "0.0000001", "currency": "usdc",
                    "reason": "too precise", "operation_key": "too precise", "merchant": "gongbu.image"}),
                "at most 6 decimal places",
            ),
        ] {
            let error = authorize_spend(body.to_string(), &state).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }

        let resolved =
            resolve_executor_spend(json!({"spend_auth_token_id": token}).to_string(), &state)
                .unwrap();
        assert_eq!(resolved.currency, "usdc");
        assert_eq!(resolved.amount_cents, 1);

        let claim_body = |currency: &str| {
            json!({
                "spend_auth_token_id": token,
                "account_id": agent.account_id,
                "amount":{"units":"5000","currency":"usdc","scale":6},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"currency": currency,
                "merchant": "gongbu.image"
            })
            .to_string()
        };
        let mismatch = claim_executor_spend(claim_body("usd"), &state).unwrap_err();
        assert!(
            mismatch
                .to_string()
                .contains("payment request does not match authorized spend"),
            "{mismatch}"
        );
        let claim = claim_executor_spend(claim_body("usdc"), &state).unwrap();
        assert_eq!(claim.status, "claimed");

        let mut receipt = precise_settlement_receipt_json(31, 4);
        receipt["actual_vendor_cost"]["currency"] = json!("usdc");
        receipt["price_model_snapshot"]["currency"] = json!("usdc");
        finalize_executor_spend(
            json!({"claim_id": claim.claim_id, "receipt": receipt}).to_string(),
            &state,
            true,
        )
        .unwrap();
        let budget = state
            .budgets
            .lock()
            .unwrap()
            .get_budgets_by_agent_id(
                &resolve_agent_id_for_user(
                    &agent.agent_id,
                    &authenticated_user_context(&state).unwrap(),
                    &state,
                )
                .unwrap(),
            )
            .into_iter()
            .find(|budget| budget.budget.currency == Currency::Usdc)
            .unwrap();
        assert_eq!(
            budget.balance.consumed_amount,
            "0.0031".parse::<Amount>().unwrap()
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn v5_requires_exact_amount_and_rejects_older_executors() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-executor-v5-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({"display_name": "Alice Example", "email": "alice@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name": "v5-executor-agent", "version": "v1"}).to_string(),
            &state,
        )
        .unwrap();
        add_policy(
            json!({"agent_id": agent.agent_id, "daily_limit": "5.00"}).to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &agent.agent_id, 500);
        let authorize = |operation_key: &str, amount: &str| {
            let authorization = authorize_spend(
                json!({
                    "operation_key": operation_key,
                    "account_id": agent.account_id,
                    "amount": amount,
                    "reason": "executor contract versions",
                    "merchant": "gongbu.image",
                })
                .to_string(),
                &state,
            )
            .unwrap();
            assert_eq!(authorization.decision, "allow");
            authorization.auth_token_id.unwrap()
        };
        let half_cent = authorize("v5-half-cent", "0.005");
        let legacy = authorize("v44-whole-cents", "1.25");

        let resolved = serde_json::to_value(
            resolve_executor_spend(
                json!({"spend_auth_token_id": half_cent}).to_string(),
                &state,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            resolved["amount"],
            json!({"units": "5000", "scale": 6, "currency": "usd", "display": "0.005"})
        );
        assert_eq!(resolved["amount_cents"], 1);

        let v5 = |token: &str, amount: Value| {
            json!({
                "spend_auth_token_id": token,
                "account_id": agent.account_id,
                "contract_version": "hubu-spend-executor-v5","target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "amount": amount,
                "merchant": "gongbu.image"
            })
        };
        let exact = json!({"units": "5000", "scale": 6, "currency": "usd"});
        let mut with_cents = v5(&half_cent, exact.clone());
        with_cents["amount_cents"] = json!(1);
        let mut unknown_version = v5(&half_cent, exact.clone());
        unknown_version["contract_version"] = json!("hubu-spend-executor-v9");
        let mut v44_with_exact = v5(&half_cent, exact.clone());
        v44_with_exact
            .as_object_mut()
            .unwrap()
            .remove("contract_version");
        for (body, expected) in [
            (
                v5(&half_cent, json!({"units": "5000", "currency": "usd"})),
                "amount.scale is required",
            ),
            (
                v5(
                    &half_cent,
                    json!({"units": "1", "scale": 2, "currency": "usd"}),
                ),
                "amount.scale must be 6",
            ),
            (
                v5(
                    &half_cent,
                    json!({"units": "-5000", "scale": 6, "currency": "usd"}),
                ),
                "non-negative integer string",
            ),
            (
                v5(
                    &half_cent,
                    json!({"units": "0", "scale": 6, "currency": "usd"}),
                ),
                "must be positive",
            ),
            (with_cents, "not amount_cents"),
            (unknown_version, "unsupported executor contract_version"),
            (v44_with_exact, "requires contract_version"),
            (
                v5(
                    &half_cent,
                    json!({"units": "5001", "scale": 6, "currency": "usd"}),
                ),
                "payment request does not match authorized spend",
            ),
            (
                v5(
                    &half_cent,
                    json!({"units": "5000", "scale": 6, "currency": "usdc"}),
                ),
                "payment request does not match authorized spend",
            ),
            (
                // The 1.25 authorization cannot be claimed as its 125-cent
                // projection's neighbour in exact units either.
                v5(
                    &legacy,
                    json!({"units": "1250001", "scale": 6, "currency": "usd"}),
                ),
                "payment request does not match authorized spend",
            ),
        ] {
            let error = claim_executor_spend(body.to_string(), &state).unwrap_err();
            assert!(error.to_string().contains(expected), "{expected}: {error}");
        }

        // A v5 executor claims the exact half cent, echoing the money
        // object resolve returned (including its display).
        let validated = validate_executor_spend(v5(&half_cent, exact).to_string(), &state).unwrap();
        assert_eq!(validated.status, "available");
        let claim = serde_json::to_value(
            claim_executor_spend(
                v5(&half_cent, resolved["amount"].clone()).to_string(),
                &state,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(claim["status"], "claimed");
        assert_eq!(claim["spend"]["amount"]["units"], "5000");
        assert_eq!(claim["spend"]["amount_cents"], 1);

        for version in ["hubu-spend-executor-v4.5", "hubu-spend-executor-v4.4"] {
            let body = json!({"contract_version":version,"spend_auth_token_id":legacy,
                "account_id":agent.account_id,"amount":{"units":"1250000","scale":6,"currency":"usd"},
                "merchant":"gongbu.image"});
            for err in [
                validate_executor_spend(body.to_string(), &state).unwrap_err(),
                claim_executor_spend(body.to_string(), &state).unwrap_err(),
            ] {
                assert!(err
                    .to_string()
                    .contains("unsupported executor contract_version"));
                assert!(err.to_string().contains(EXECUTOR_CONTRACT));
            }
        }
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn executor_claims_a_sub_cent_authorization_only_at_exact_precision() {
        let (path, state, agent, authorization) = setup_executor_authorization("sub-cent-claim");
        let token_id: SpendAuthTokenId = authorization
            .auth_token_id
            .clone()
            .unwrap()
            .parse()
            .unwrap();
        {
            // Store the authorization as an exact sub-cent amount whose cent
            // projection (rounded up) is still the 500 cents executors see.
            let mut spend = state.spend.lock().unwrap();
            let token = spend.auth_token_record(&token_id).unwrap();
            let mut decision = spend.decision_record(&token.spend_decision_id).unwrap();
            decision.request.amount = "4.999995".parse().unwrap();
            *spend = SpendManager::from_records(vec![decision], vec![token]);
        }
        let claim = |units: i64| {
            claim_executor_spend(
                json!({
                    "spend_auth_token_id": token_id.to_string(),
                    "account_id": agent.account_id,
                    "amount":{"units":units.to_string(),"currency":"usd","scale":6},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                    "merchant": "gongbu.image"
                })
                .to_string(),
                &state,
            )
        };
        let mismatch = claim(5000000).unwrap_err();
        assert!(
            mismatch
                .to_string()
                .contains("payment request does not match authorized spend"),
            "{mismatch}"
        );
        assert_eq!(
            claim(4999995).expect("exact amount claims").status,
            "claimed"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn executor_can_claim_and_settle_authorized_spend() {
        let (path, state, agent, authorization) = setup_executor_authorization("executor-settle");
        let operation_key = authorization.operation_key.clone();
        let token = authorization
            .auth_token_id
            .clone()
            .expect("authorization should issue a token");
        let authorization_retry = authorize_spend(
            json!({
                "operation_key": operation_key,
                "account_id": agent.account_id,
                "amount": "5.00",
                "reason": "hubu-logo-demo",
                "merchant": "gongbu.image",
            })
            .to_string(),
            &state,
        )
        .expect("authorization retry should return the original authorization record");
        assert_eq!(authorization_retry.decision_id, authorization.decision_id);
        assert_eq!(authorization_retry.operation_key, operation_key);
        assert_eq!(
            authorization_retry.auth_token_id,
            authorization.auth_token_id
        );
        assert_eq!(
            authorization_retry
                .budget_hold
                .as_ref()
                .expect("authorization retry should return the hold")
                .hold_id,
            authorization
                .budget_hold
                .as_ref()
                .expect("authorization should return the hold")
                .hold_id
        );

        let conflict = authorize_spend(
            json!({
                "operation_key": operation_key,
                "account_id": agent.account_id,
                "amount": "4.99",
                "reason": "hubu-logo-demo",
                "merchant": "gongbu.image",
            })
            .to_string(),
            &state,
        )
        .expect_err("an operation key cannot be reused for different spend scope");
        assert!(conflict
            .to_string()
            .contains("changed scope retry is unsafe"));

        let request = json!({
            "spend_auth_token_id": token,
            "account_id": agent.account_id,
            "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
            "merchant": "gongbu.image",
            "task_id": "hubu-logo-demo",
        });

        let claim =
            claim_executor_spend(request.to_string(), &state).expect("executor spend should claim");
        assert_eq!(claim.spend.agent_id, agent.agent_id);
        assert_eq!(claim.spend.account_id, agent.account_id);
        assert_eq!(claim.spend.merchant.as_deref(), Some("gongbu.image"));
        assert_eq!(claim.spend.task_id.as_deref(), Some("hubu-logo-demo"));
        assert_eq!(claim.status, "claimed");
        assert_eq!(claim.spend.budget_hold.status, "claimed");

        let retry = claim_executor_spend(request.to_string(), &state)
            .expect("same executor execution should recover its existing claim");
        assert_eq!(retry.claim_id, claim.claim_id);
        assert_eq!(retry.status, "claimed");
        assert_eq!(retry.spend.budget_hold.status, "claimed");

        let finalize = json!({
            "claim_id": claim.claim_id,
            "receipt": precise_settlement_receipt_json(3_991, 3),
        });
        let settlement = settle_executor_spend(finalize.to_string(), &state)
            .expect("executor spend should settle");
        assert_eq!(settlement.status, "settled");
        assert_eq!(settlement.spend.budget_hold.status, "settled");
        assert_eq!(
            settlement.spend.budget_hold.consumed_amount.units,
            "3991000"
        );
        assert_eq!(settlement.spend.budget_hold.frozen_amount.units, "0");
        assert_eq!(
            settlement.spend.budget_hold.remaining_amount.units,
            "1009000"
        );
        assert_eq!(settlement.receipt.authorized_max.units, "5000000");
        assert_eq!(settlement.receipt.actual_vendor_cost.amount, 3_991);
        assert_eq!(settlement.receipt.actual_vendor_cost.scale, 3);
        assert_eq!(settlement.receipt.budget_charge.units, "3991000");
        assert_eq!(settlement.receipt.released_amount.units, "1009000");
        assert_eq!(settlement.receipt.overrun_amount.units, "0");

        let replay = settle_executor_spend(finalize.to_string(), &state)
            .expect("identical executor settlement should replay");
        assert_eq!(replay.settlement_id, settlement.settlement_id);
        assert_eq!(replay.status, "settled");
        assert_eq!(replay.spend.budget_hold.consumed_amount.units, "3991000");
        assert_eq!(replay.spend.budget_hold.frozen_amount.units, "0");

        let claim_replay = claim_executor_spend(request.to_string(), &state)
            .expect("claim retry should return the stored terminal authorization record state");
        assert_eq!(claim_replay.claim_id, claim.claim_id);
        assert_eq!(claim_replay.status, "settled");

        let authorization_replay = authorize_spend(
            json!({
                "operation_key": operation_key,
                "account_id": agent.account_id,
                "amount": "5.00",
                "reason": "hubu-logo-demo",
                "merchant": "gongbu.image",
            })
            .to_string(),
            &state,
        )
        .expect("authorization retry should return terminal authorization record state");
        assert_eq!(authorization_replay.decision_id, authorization.decision_id);
        assert_eq!(
            authorization_replay.auth_token_id,
            authorization.auth_token_id
        );
        assert_eq!(
            authorization_replay
                .budget_hold
                .expect("terminal authorization replay should return the hold")
                .status,
            "settled"
        );

        let validate_request = json!({
            "spend_auth_token_id": token,
            "account_id": agent.account_id,
            "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
            "merchant": "gongbu.image",
            "task_id": "hubu-logo-demo",
        });
        let retry_error = validate_executor_spend(validate_request.to_string(), &state)
            .expect_err("settled token should not validate again");
        assert!(retry_error
            .to_string()
            .contains("spend auth token has already been used"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn explicit_task_id_and_reason_are_independent_and_claim_uses_authorized_snapshot() {
        let (path, state, agent, authorization) = setup_executor_authorization_with_identity(
            "separate-task-reason",
            Some(json!("linear:HUB-73")),
            "Generate a release artifact",
        );
        assert_eq!(authorization.task_id.as_deref(), Some("linear:HUB-73"));
        assert_eq!(authorization.reason, "Generate a release artifact");
        assert_ne!(authorization.operation_key, "linear:HUB-73");

        let token = authorization.auth_token_id.clone().unwrap();
        let mismatch = validate_executor_spend(
            json!({
                "spend_auth_token_id": token,
                "account_id": agent.account_id,
                "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "merchant": "gongbu.image",
                "task_id": "spoofed-task"
            })
            .to_string(),
            &state,
        )
        .unwrap_err();
        assert!(mismatch.to_string().contains("authoritative authorization"));

        let claim = claim_executor_spend(
            json!({
                "spend_auth_token_id": authorization.auth_token_id,
                "account_id": agent.account_id,
                "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "merchant": "gongbu.image"
            })
            .to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(claim.spend.task_id.as_deref(), Some("linear:HUB-73"));
        assert_eq!(claim.spend.reason, "Generate a release artifact");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn explicit_null_task_id_survives_replay_and_restart() {
        let (path, state, agent, authorization) = setup_executor_authorization_with_identity(
            "null-task-restart",
            Some(Value::Null),
            "Spend without business correlation",
        );
        assert!(authorization.task_id.is_none());
        let decision_id = authorization.decision_id.clone();
        drop(state);

        let restarted = ServerState::new_with_db_path(&path).unwrap();
        let replay = authorize_spend(
            json!({
                "operation_key": "null-task-restart-operation",
                "account_id": agent.account_id,
                "amount": "5.00",
                "reason": "Spend without business correlation",
                "task_id": null,
                "merchant": "gongbu.image"
            })
            .to_string(),
            &restarted,
        )
        .unwrap();
        assert_eq!(replay.decision_id, decision_id);
        assert!(replay.task_id.is_none());
        assert!(replay.idempotent_replay);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn agents_owned_by_one_user_can_reuse_operation_keys_independently() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-agent-job-namespace-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create one user");

        let first_agent = register_agent(
            json!({"name": "first-agent", "version": "v1"}).to_string(),
            &state,
        )
        .expect("first agent should register");
        let second_agent = register_agent(
            json!({"name": "second-agent", "version": "v1"}).to_string(),
            &state,
        )
        .expect("second agent should register");

        for agent in [&first_agent, &second_agent] {
            add_policy(
                json!({
                    "agent_id": agent.agent_id,
                    "daily_limit": "5.00",
                })
                .to_string(),
                &state,
            )
            .expect("agent policy should be added");
            create_test_agent_budget(&state, &agent.agent_id, 500);
        }

        let operation_key = "shared-platform-operation";
        let first_authorization = authorize_spend(
            json!({
                "operation_key": operation_key,
                "account_id": first_agent.account_id,
                "amount": "5.00",
                "reason": "first-agent-task",
                "merchant": "gongbu.image",
            })
            .to_string(),
            &state,
        )
        .expect("first agent should authorize its job");
        let second_authorization = authorize_spend(
            json!({
                "operation_key": operation_key,
                "account_id": second_agent.account_id,
                "amount": "5.00",
                "reason": "second-agent-task",
                "merchant": "gongbu.image",
            })
            .to_string(),
            &state,
        )
        .expect("second agent should reuse the same platform operation key");
        assert_ne!(
            first_authorization.decision_id,
            second_authorization.decision_id
        );
        let first_claim_request = json!({
            "spend_auth_token_id": first_authorization.auth_token_id,
            "account_id": first_agent.account_id,
            "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
            "merchant": "gongbu.image",
            "task_id": "first-agent-task",
        });
        let second_claim_request = json!({
            "spend_auth_token_id": second_authorization.auth_token_id,
            "account_id": second_agent.account_id,
            "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
            "merchant": "gongbu.image",
            "task_id": "second-agent-task",
        });
        let first_claim = claim_executor_spend(first_claim_request.to_string(), &state)
            .expect("first agent job should claim");
        let second_claim = claim_executor_spend(second_claim_request.to_string(), &state)
            .expect("second agent job should claim independently");
        assert_ne!(first_claim.claim_id, second_claim.claim_id);

        settle_executor_spend(
            json!({
                "claim_id": first_claim.claim_id,
                "receipt": settlement_receipt_json(400),
            })
            .to_string(),
            &state,
        )
        .expect("first agent job should settle");

        let first_replay = claim_executor_spend(first_claim_request.to_string(), &state)
            .expect("first agent should recover its terminal state");
        let second_replay = claim_executor_spend(second_claim_request.to_string(), &state)
            .expect("second agent claim should remain independent");
        assert_eq!(first_replay.status, "settled");
        assert_eq!(second_replay.status, "claimed");

        std::fs::remove_file(path).ok();
    }

    fn token_identified_claim_request(
        agent: &RegisterAgentHttpResponse,
        authorization: &SpendHttpResponse,
    ) -> Value {
        json!({
            "spend_auth_token_id": authorization.auth_token_id.clone().expect("token"),
            "account_id": agent.account_id,
            "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
            "merchant": "gongbu.image",
        })
    }

    #[test]
    fn token_identified_claim_and_claim_identified_settlement_replay() {
        let (path, state, agent, authorization) =
            setup_executor_authorization("executor-v44-settle");
        let claim_request = token_identified_claim_request(&agent, &authorization);

        let claim = claim_executor_spend(claim_request.to_string(), &state)
            .expect("a token-identified claim should not need the operation key");
        assert_eq!(claim.status, "claimed");
        assert_eq!(claim.spend.decision_id, authorization.decision_id);
        assert_eq!(
            claim.signed.as_ref().unwrap().grant.operation_key,
            format!("hubu-decision:{}", authorization.decision_id)
        );
        assert!(!serde_json::to_string(&claim)
            .unwrap()
            .contains(&authorization.operation_key));
        let claim_replay = claim_executor_spend(claim_request.to_string(), &state)
            .expect("token-identified claim replay");
        assert_eq!(claim_replay.claim_id, claim.claim_id);
        assert_eq!(claim_replay.signed, claim.signed);
        let mut changed = claim_request.clone();
        changed["cost_hash"] = json!("b".repeat(64));
        assert!(claim_executor_spend(changed.to_string(), &state).is_err());

        let settled = settle_executor_spend(
            json!({"claim_id": claim.claim_id, "receipt": settlement_receipt_json(400)})
                .to_string(),
            &state,
        )
        .expect("settle by claim id");
        assert_eq!(settled.claim_id, claim.claim_id);
        assert_eq!(settled.receipt.budget_charge.whole_cents(), 400);
        assert_eq!(settled.spend.budget_hold.consumed_amount.whole_cents(), 400);

        // The claim id names the same claim and replays the stored settlement
        // without consuming budget again.
        let replay = settle_executor_spend(
            json!({"claim_id": claim.claim_id, "receipt": settlement_receipt_json(400)})
                .to_string(),
            &state,
        )
        .expect("identical settlement replays by claim id");
        assert_eq!(replay.settlement_id, settled.settlement_id);
        assert_eq!(replay.receipt.created_at, settled.receipt.created_at);
        assert_eq!(replay.spend.budget_hold.consumed_amount.whole_cents(), 400);

        let retired = settle_executor_spend(
            json!({
                "agent_id": agent.agent_id,
                "operation_key": authorization.operation_key,
                "receipt": settlement_receipt_json(400),
            })
            .to_string(),
            &state,
        )
        .expect_err("the retired v4.3 finalization identity is rejected");
        assert!(retired
            .to_string()
            .contains("agent_id and operation_key are no longer accepted"));

        let changed = settle_executor_spend(
            json!({"claim_id": claim.claim_id, "receipt": settlement_receipt_json(399)})
                .to_string(),
            &state,
        )
        .expect_err("a changed receipt must conflict");
        assert!(changed
            .to_string()
            .contains("settlement receipt does not match the original settlement"));
        let release =
            release_executor_spend(json!({"claim_id": claim.claim_id}).to_string(), &state)
                .expect_err("release cannot erase a settlement");
        assert!(release.to_string().contains("already been settled"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn claim_replay_recovers_lost_claim_id_after_token_expiry_for_release() {
        let lease_config = LeaseConfig {
            authorization_ttl_seconds: 1,
            ..LeaseConfig::default()
        };
        let (path, state, agent, authorization) =
            setup_executor_authorization_with_lease_config("executor-v44-release", lease_config);
        let claim_request = token_identified_claim_request(&agent, &authorization);
        // The executor never observes this claim response.
        let lost = claim_executor_spend(claim_request.to_string(), &state)
            .expect("claim before authorization expiry");
        std::thread::sleep(std::time::Duration::from_millis(1_100));

        // Replaying the identical claim recovers the same claim after the
        // authorization itself expired.
        let recovered = claim_executor_spend(claim_request.to_string(), &state)
            .expect("claim replay recovers the claim after authorization expiry");
        assert_eq!(recovered.claim_id, lost.claim_id);
        assert_eq!(recovered.claimed_at, lost.claimed_at);
        let released =
            release_executor_spend(json!({"claim_id": recovered.claim_id}).to_string(), &state)
                .expect("release by the recovered claim id");
        assert_eq!(released.status, "released");
        assert_eq!(released.spend.budget_hold.frozen_amount.whole_cents(), 0);
        assert_eq!(
            released.spend.budget_hold.remaining_amount.whole_cents(),
            500
        );

        let replay =
            release_executor_spend(json!({"claim_id": released.claim_id}).to_string(), &state)
                .expect("release replays by claim id");
        assert_eq!(replay.finalized_at, released.finalized_at);
        assert_eq!(replay.spend.budget_hold.remaining_amount.whole_cents(), 500);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn executor_finalization_is_claim_identified_and_rejects_retired_fields() {
        let (path, state, agent, authorization) =
            setup_executor_authorization("executor-v44-identity");
        let token = authorization.auth_token_id.clone().expect("token");

        let unknown = release_executor_spend(
            json!({"claim_id": SpendExecutorClaimId::new().to_string()}).to_string(),
            &state,
        )
        .expect_err("an unknown claim has nothing to finalize");
        assert!(
            unknown.to_string().contains("unknown executor spend claim"),
            "{unknown}"
        );

        for (field, value) in [
            ("operation_key", json!(authorization.operation_key)),
            ("agent_id", json!(agent.agent_id)),
            ("executor_execution_id", json!("legacy-execution")),
            ("operation_key", Value::Null),
            ("agent_id", Value::Null),
        ] {
            let mut retired = token_identified_claim_request(&agent, &authorization);
            retired[field] = value;
            for (route, error) in [
                (
                    "claim",
                    claim_executor_spend(retired.to_string(), &state)
                        .expect_err("retired v4.3 claim identity is rejected"),
                ),
                (
                    "validate",
                    validate_executor_spend(retired.to_string(), &state)
                        .expect_err("retired v4.3 validate identity is rejected"),
                ),
                (
                    "resolve",
                    resolve_executor_spend(
                        json!({
                            "spend_auth_token_id": retired["spend_auth_token_id"],
                            field: retired[field],
                        })
                        .to_string(),
                        &state,
                    )
                    .expect_err("retired v4.3 resolve identity is rejected"),
                ),
            ] {
                assert!(
                    error.to_string().contains("retired v4.3 identity fields"),
                    "{route} {field}: {error}"
                );
            }
        }
        let claim = claim_executor_spend(
            token_identified_claim_request(&agent, &authorization).to_string(),
            &state,
        )
        .expect("claim");
        for (body, expected) in [
            (
                json!({"spend_auth_token_id": token}),
                "replay the identical claim with the same spend_auth_token_id",
            ),
            (
                json!({"spend_auth_token_id": token, "claim_id": claim.claim_id}),
                "is identified by claim_id",
            ),
            (
                json!({
                    "claim_id": claim.claim_id,
                    "agent_id": agent.agent_id,
                    "operation_key": authorization.operation_key,
                }),
                "retired v4.3 identity fields",
            ),
            (json!({}), "requires claim_id"),
            (
                json!({"claim_id": claim.claim_id, "evidence": "not an executor field"}),
                "provider_reference",
            ),
        ] {
            let response = route(
                authenticated_json_request("/spend/executor/release", body.clone()),
                &state,
            );
            assert_eq!(response.status, 400, "{body}");
            assert!(
                response.body["error"]
                    .as_str()
                    .is_some_and(|error| error.contains(expected)),
                "{body} -> {}",
                response.body
            );
        }
        let still_claimed = get_executor_claim(Some(&claim.claim_id), &state).unwrap();
        assert_eq!(still_claimed.status, "claimed");

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn executor_release_returns_budget_and_blocks_reuse() {
        let (path, state, agent, authorization) = setup_executor_authorization("executor-release");
        let token = authorization
            .auth_token_id
            .clone()
            .expect("authorization should issue a token");
        let request = json!({
            "spend_auth_token_id": token,
            "account_id": agent.account_id,
            "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
            "merchant": "gongbu.image",
            "task_id": "hubu-logo-demo",
        });

        let claim =
            claim_executor_spend(request.to_string(), &state).expect("executor spend should claim");
        let release_request = json!({
            "claim_id": claim.claim_id,
        });
        let release = release_executor_spend(release_request.to_string(), &state)
            .expect("executor spend should release");
        assert_eq!(release.status, "released");
        assert_eq!(release.spend.budget_hold.status, "released");
        assert_eq!(release.spend.budget_hold.consumed_amount.whole_cents(), 0);
        assert_eq!(release.spend.budget_hold.frozen_amount.whole_cents(), 0);
        assert_eq!(
            release.spend.budget_hold.remaining_amount.whole_cents(),
            500
        );

        let replay = release_executor_spend(release_request.to_string(), &state)
            .expect("identical executor release should replay");
        assert_eq!(replay.status, "released");
        assert_eq!(replay.spend.budget_hold.frozen_amount.whole_cents(), 0);
        assert_eq!(replay.spend.budget_hold.remaining_amount.whole_cents(), 500);

        let validate_request = json!({
            "spend_auth_token_id": token,
            "account_id": agent.account_id,
            "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
            "merchant": "gongbu.image",
            "task_id": "hubu-logo-demo",
        });
        let retry_error = validate_executor_spend(validate_request.to_string(), &state)
            .expect_err("released hold should not validate again");
        assert!(retry_error
            .to_string()
            .contains("spend auth token has been revoked"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn expired_claim_lookup_queue_and_human_reconciliation_restore_budget_usability() {
        let mut lease_config = LeaseConfig::default();
        lease_config
            .lease_profiles
            .get_mut("default")
            .expect("default lease profile should exist")
            .claim_ttl_seconds = 1;
        let (path, state, agent, authorization) =
            setup_executor_authorization_with_lease_config("executor-reconciliation", lease_config);
        let claim = claim_executor_spend(
            json!({
                "spend_auth_token_id": authorization
                    .auth_token_id
                    .expect("authorization should issue a token"),
                "account_id": agent.account_id,
                "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "merchant": "gongbu.image",
                "task_id": "hubu-logo-demo",
            })
            .to_string(),
            &state,
        )
        .expect("executor should claim authorization");

        let active = get_executor_claim(Some(&claim.claim_id), &state)
            .expect("active claim status should be readable");
        assert!(!active.reconciliation_required);
        assert!(active.poll_inspection.is_none());
        let inspect = || {
            let query = HashMap::from([
                ("claim_id".into(), claim.claim_id.clone()),
                ("poll_nonce".into(), grant::poll_nonce().unwrap()),
                ("operation_hash".into(), "a".repeat(64)),
            ]);
            inspect_executor_poll(&query, &state)
                .unwrap()
                .poll_inspection
        };
        let proof = inspect().expect("the active claim permits inspection");
        assert_eq!(proof.inspection.expires_at, active.claim_expires_at);
        assert_eq!(
            proof.inspection.grant_hash,
            claim.signed.as_ref().unwrap().digest()
        );
        assert_ne!(
            proof.inspection.poll_nonce,
            inspect().unwrap().inspection.poll_nonce
        );
        let mixed_mode_error = finalize_executor_spend(
            json!({
                "claim_id": claim.claim_id,
                "operation_key": "executor-reconciliation-operation",
                "agent_id": agent.agent_id,
                "provider_reference": "must-not-mix",
                "evidence": "must-not-mix",
            })
            .to_string(),
            &state,
            true,
        )
        .expect_err("executor and reconciliation request fields must not be mixed");
        assert!(mixed_mode_error
            .to_string()
            .contains("executor and human reconciliation request fields must not be mixed"));
        assert!(list_executor_claims_requiring_reconciliation(&state)
            .unwrap()
            .claims
            .is_empty());

        std::thread::sleep(std::time::Duration::from_millis(1_100));

        assert!(inspect().is_none(), "the lease expired");
        let normal_error = finalize_executor_spend(
            json!({
                "claim_id": claim.claim_id,
                "receipt": settlement_receipt_json(400),
            })
            .to_string(),
            &state,
            true,
        )
        .expect_err("normal settlement should reject an expired claim");
        assert!(normal_error
            .to_string()
            .contains("expired and requires reconciliation"));

        let queue = list_executor_claims_requiring_reconciliation(&state)
            .expect("reconciliation queue should list");
        assert_eq!(queue.claims.len(), 1);
        assert_eq!(queue.claims[0].claim_id, claim.claim_id);
        assert!(queue.claims[0].reconciliation_required);
        assert_eq!(
            queue.claims[0]
                .spend
                .budget_hold
                .frozen_amount
                .whole_cents(),
            500
        );

        let reconciliation_body = json!({
            "claim_id": claim.claim_id,
            "provider_reference": "openai-request-abc123",
            "evidence": "Provider usage export shows a completed billed request.",
            "receipt": settlement_receipt_json(400),
        });
        // Reconciliation is an owner action: the bearer and the retired
        // capability are not enough without the owner's confirmation.
        deny_presence(&state);
        let mut refused_request =
            authenticated_json_request("/spend/executor/settle", reconciliation_body.clone());
        refused_request.headers.insert(
            RECONCILIATION_CAPABILITY_HEADER.to_string(),
            TEST_RECONCILIATION_TOKEN.to_string(),
        );
        let refused = route(refused_request, &state);
        assert_eq!(refused.status, 403);
        assert_eq!(refused.body["error_code"], "owner_presence_denied");
        assert_eq!(
            list_executor_claims_requiring_reconciliation(&state)
                .unwrap()
                .claims
                .len(),
            1
        );
        state.presence.set_provider(Arc::new(
            owner_presence::FixtureProvider::parse("confirm").unwrap(),
        ));

        let human_request =
            authenticated_json_request("/spend/executor/settle", reconciliation_body);
        let human_response = route(human_request, &state);
        assert_eq!(human_response.status, 200);
        assert!(inspect().is_none(), "the claim was reconciled");
        let reconciled = human_response.body;
        assert_eq!(reconciled["status"], "settled");
        assert_eq!(
            reconciled["reconciliation_outcome"].as_str(),
            Some("vendor_billed")
        );
        assert_eq!(
            reconciled["provider_reference"].as_str(),
            Some("openai-request-abc123")
        );
        assert!(reconciled["reconciled_by_user_id"].is_string());
        assert_eq!(
            test_amount_units(&reconciled["spend"]["budget_hold"]["frozen_amount"]),
            0
        );
        assert_eq!(
            test_amount_units(&reconciled["spend"]["budget_hold"]["consumed_amount"]),
            4000000
        );
        assert_eq!(
            test_amount_units(&reconciled["spend"]["budget_hold"]["remaining_amount"]),
            1000000
        );
        assert!(list_executor_claims_requiring_reconciliation(&state)
            .unwrap()
            .claims
            .is_empty());

        let status = get_executor_claim(Some(&claim.claim_id), &state)
            .expect("reconciled claim status should remain readable");
        assert_eq!(
            status.reconciliation_outcome.as_deref(),
            reconciled["reconciliation_outcome"].as_str()
        );
        assert_eq!(status.evidence.as_deref(), reconciled["evidence"].as_str());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn independent_observer_records_idle_expiry_without_touching_financial_state() {
        let (path, state, agent, authorization) = setup_executor_authorization("idle-observer");
        let claim = claim_executor_spend(
            json!({
                "spend_auth_token_id": authorization.auth_token_id.unwrap(),
                "account_id": agent.account_id, "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "merchant": "gongbu.image", "task_id": "hubu-logo-demo",
            })
            .to_string(),
            &state,
        )
        .unwrap();
        let owner = authenticated_user_context(&state).unwrap().user_id;
        let persisted_claim = state
            .spend
            .lock()
            .unwrap()
            .executor_claim_records_for_owner(&owner)
            .remove(0);
        let observer =
            financial_observer::FinancialObserver::start(Arc::clone(&state.governance)).unwrap();
        // Holding both managers proves the independent worker needs only the
        // durable repository; no request or reconciliation-queue read is made.
        let spend = state.spend.lock().unwrap();
        let budgets = state.budgets.lock().unwrap();
        observer.observe_at(persisted_claim.expires_at);
        let snapshot = state
            .governance
            .lock()
            .unwrap()
            .lifecycle_snapshot(&owner, None)
            .unwrap();
        let required: Vec<_> = snapshot
            .events
            .iter()
            .filter(|e| {
                serde_json::to_value(&e.event).unwrap()["fact"]["kind"] == "reconciliation_required"
            })
            .collect();
        assert_eq!(required.len(), 1);
        assert_eq!(
            spend.executor_claim_records_for_owner(&owner)[0].status,
            SpendExecutorClaimStatus::Claimed
        );
        let decision_id = spend
            .auth_token_record(&persisted_claim.spend_auth_token_id)
            .unwrap()
            .spend_decision_id;
        assert!(matches!(
            budgets
                .get_budget_hold_by_spend_decision(&decision_id)
                .unwrap()
                .status,
            BudgetHoldStatus::Claimed
        ));
        drop(budgets);
        drop(spend);
        observer.observe_at(persisted_claim.expires_at + chrono::Duration::seconds(1));
        assert_eq!(
            state
                .governance
                .lock()
                .unwrap()
                .lifecycle_snapshot(&owner, None)
                .unwrap()
                .watermark,
            snapshot.watermark
        );
        drop(observer);
        assert_eq!(
            get_executor_claim(Some(&claim.claim_id), &state)
                .unwrap()
                .status,
            "claimed"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn executor_claim_survives_restart_and_can_settle() {
        let (path, state, agent, authorization) =
            setup_executor_authorization("executor-claim-restart");
        let claim = claim_executor_spend(
            json!({
                "spend_auth_token_id": authorization
                    .auth_token_id
                    .expect("authorization should issue a token"),
                "account_id": agent.account_id,
                "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "merchant": "gongbu.image",
                "task_id": "hubu-logo-demo",
            })
            .to_string(),
            &state,
        )
        .expect("executor should claim before restart");
        drop(state);

        let restarted =
            ServerState::new_with_db_path(&path).expect("server should reload claimed state");
        let authorization_replay = authorize_spend(
            json!({
                "operation_key": authorization.operation_key,
                "account_id": agent.account_id,
                "amount": "5.00",
                "reason": "hubu-logo-demo",
                "merchant": "gongbu.image",
            })
            .to_string(),
            &restarted,
        )
        .expect("authorization retry should survive restart");
        assert_eq!(authorization_replay.decision_id, authorization.decision_id);
        assert_eq!(
            authorization_replay.operation_key,
            authorization.operation_key
        );
        assert_eq!(
            authorization_replay
                .budget_hold
                .expect("replayed authorization should return the claimed hold")
                .status,
            "claimed"
        );
        let settlement = settle_executor_spend(
            json!({
                "claim_id": claim.claim_id,
                "receipt": settlement_receipt_json(400),
            })
            .to_string(),
            &restarted,
        )
        .expect("reloaded claim should settle");
        assert_eq!(settlement.status, "settled");
        assert_eq!(settlement.spend.budget_hold.status, "settled");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn typed_execution_scope_is_exactly_bound_across_restart_and_claim() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-typed-scope-restart-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).unwrap();
        init(
            json!({"display_name":"Alice Example","email":"alice@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name":"typed-scope-agent","version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        add_policy(
            json!({"agent_id":agent.agent_id,"daily_limit": "5.00"}).to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &agent.agent_id, 500);
        let scope = json!({
            "schema_version": 1,
            "provider": "provider:google:gemini-developer",
            "executor": "executor:gongbu:image",
            "capability": "capability:image:generate",
            "billing_merchant": "merchant:google"
        });
        let authorization = authorize_spend(
            json!({
                "operation_key":"typed-scope-operation",
                "account_id":agent.account_id,
                "amount": "5.00",
                "reason":"typed image generation",
                "execution_scope":scope
            })
            .to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(
            authorization
                .execution_scope
                .as_ref()
                .unwrap()
                .provider
                .display_name,
            "Google Gemini Developer API"
        );

        let mut broadened = authorization.execution_scope.clone().unwrap();
        broadened.billing_merchant = scope_identity("merchant:unlisted", "Unlisted merchant");
        let rejected = claim_executor_spend(
            json!({
                "spend_auth_token_id":authorization.auth_token_id,
                "account_id":agent.account_id,
                "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "execution_scope":broadened,
                "task_id":"typed image generation"
            })
            .to_string(),
            &state,
        )
        .unwrap_err();
        assert!(rejected
            .to_string()
            .contains("unknown execution scope identifier"));

        let claim = claim_executor_spend(
            json!({
                "spend_auth_token_id":authorization.auth_token_id,
                "account_id":agent.account_id,
                "amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                "execution_scope":authorization.execution_scope,
                "task_id":"typed image generation"
            })
            .to_string(),
            &state,
        )
        .unwrap();
        drop(state);
        let restarted = ServerState::new_with_db_path(&path).unwrap();
        let restored = get_executor_claim(Some(&claim.claim_id), &restarted).unwrap();
        assert_eq!(
            restored.spend.execution_scope.unwrap().provider.id,
            "provider:google:gemini-developer"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn schema_v2_scope_lets_policy_tier_by_model_and_image_size() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-creative-tiers-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).unwrap();
        init(
            json!({"display_name":"Alice Example","email":"alice@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name":"creative-tier-agent","version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        add_policy(
            json!({
                "agent_id": agent.agent_id,
                "policy_yaml": include_str!("../../../policies/creative-tiers.yaml"),
            })
            .to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &agent.agent_id, 500);
        let scope = |model: &str, image_size: &str| {
            json!({
                "schema_version": 2,
                "provider": "provider:google:gemini-developer",
                "executor": "executor:gongbu:image",
                "capability": "capability:image:generate",
                "billing_merchant": "merchant:google",
                "model": model,
                "image_size": image_size
            })
        };
        let authorize = |key: &str, amount: &str, scope: Value| {
            authorize_spend(
                json!({
                    "operation_key": key,
                    "account_id": agent.account_id,
                    "amount": amount,
                    "reason": "creative tier",
                    "execution_scope": scope
                })
                .to_string(),
                &state,
            )
        };

        let draft = authorize(
            "creative-draft",
            "0.039",
            scope("gemini-3.1-flash-image", "1k"),
        )
        .unwrap();
        assert_eq!(draft.decision, "allow");
        let draft_scope = draft.execution_scope.clone().unwrap();
        assert_eq!(draft_scope.schema_version, 2);
        assert_eq!(draft_scope.model.as_deref(), Some("gemini-3.1-flash-image"));
        assert_eq!(draft_scope.image_size.as_deref(), Some("1k"));
        let inputs = serde_json::to_value(&draft.scope_inputs).unwrap();
        assert_eq!(inputs["image_size"]["value"], "1k");
        assert_eq!(inputs["image_size"]["source"], "supplied");

        // The same small amount at 4k is escalated by size, not amount.
        let final_render = authorize(
            "creative-final",
            "0.039",
            scope("gemini-3.1-flash-image", "4k"),
        )
        .unwrap();
        assert_eq!(final_render.decision, "needs_approval");
        assert_eq!(
            final_render.reasons,
            ["high-resolution finals need human approval"]
        );
        assert_eq!(
            final_render
                .approval
                .unwrap()
                .review
                .execution_scope
                .unwrap()
                .image_size
                .as_deref(),
            Some("4k")
        );

        let denied = authorize("creative-denied", "0.039", scope("unlisted-model", "1k")).unwrap();
        assert_eq!(denied.decision, "deny");

        let rejected = authorize(
            "creative-malformed",
            "0.039",
            scope("gemini-3.1-flash-image", "4K"),
        )
        .unwrap_err();
        assert!(rejected
            .to_string()
            .contains("invalid execution scope image_size"));

        // The executor must assert the complete v2 scope; a different size
        // cannot claim the draft authorization.
        let mut resized = draft_scope.clone();
        resized.image_size = Some("4k".into());
        let claim = |scope: &ExecutionScope| {
            claim_executor_spend(
                json!({
                    "spend_auth_token_id": draft.auth_token_id,
                    "account_id": agent.account_id,
                    "contract_version": "hubu-spend-executor-v5","target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),
                    "amount": {"units": "39000", "scale": 6, "currency": "usd"},
                    "execution_scope": scope
                })
                .to_string(),
                &state,
            )
        };
        assert!(claim(&resized).is_err());
        let claimed = claim(&draft_scope).unwrap();
        assert_eq!(
            claimed.spend.execution_scope.unwrap().image_size.as_deref(),
            Some("1k")
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn flux_edit_scope_reaches_quality_policy() {
        let path = std::env::temp_dir().join(format!("hubu-flux-edit-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).unwrap();
        init(
            json!({"display_name":"Alice","email":"alice@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name":"flux-editor","version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        add_policy(
            json!({"agent_id":agent.agent_id,"policy_yaml":r#"
id: flux_edit_quality
version: 2026-11-04.1
default_effect: needs_approval
rules:
  - id: ceiling
    effect: deny
    reason: fifty cent ceiling
    when:
      op: gt
      field: amount
      value:
        money: "0.50"
  - id: drafts
    effect: allow
    reason: one k drafts
    when:
      op: eq
      field: image_size
      value:
        string: "1k"
"#})
            .to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &agent.agent_id, 500);
        for (key, size, amount, expected) in [
            ("flux-edit-draft", "1k", "0.016", "allow"),
            ("flux-edit-review", "2k", "0.02", "needs_approval"),
            ("flux-edit-ceiling", "1k", "0.51", "deny"),
        ] {
            let response = route(
                authenticated_json_request(
                    "/spend/authorize",
                    json!({
                        "operation_key":key,"account_id":agent.account_id,"amount":amount,
                        "reason":"FLUX edit qualification",
                        "execution_scope":{
                            "schema_version":2,"provider":"provider:black-forest-labs:flux",
                            "executor":"executor:gongbu:image","capability":"capability:image:edit",
                            "billing_merchant":"merchant:black-forest-labs",
                            "model":"flux-2-klein-4b","image_size":size
                        }
                    }),
                ),
                &state,
            );
            assert_eq!(response.status, 200, "{key}: {:?}", response.body);
            assert_eq!(response.body["decision"], expected);
            assert_eq!(
                response.body["auth_token_id"].is_string(),
                expected == "allow"
            );
        }
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn gemini_pro_caps_need_approval_or_are_denied_before_any_token_exists() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-gemini-pro-caps-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).unwrap();
        init(
            json!({"display_name":"Alice Example","email":"alice@example.com"}).to_string(),
            &state,
        )
        .unwrap();
        let agent = register_agent(
            json!({"name":"gemini-pro-agent","version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        // The dogfood shape: drafts run, a roughly 14¢ Pro cap needs a human,
        // and caps over 20¢ are denied.
        add_policy(
            json!({
                "agent_id": agent.agent_id,
                "policy_yaml": r#"
id: gemini_pro_caps
version: 2026-10-28.1
default_effect: needs_approval
rules:
  - id: deny_over_twenty_cents
    effect: deny
    reason: an image request may not exceed USD 0.20
    when:
      op: gt
      field: amount
      value:
        money: "0.20"
  - id: allow_drafts
    effect: allow
    reason: drafts up to USD 0.10 run without approval
    when:
      op: lte
      field: amount
      value:
        money: "0.10"
"#,
            })
            .to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &agent.agent_id, 500);
        let authorize = |key: &str, amount: &str, model: &str, image_size: &str| {
            route(
                authenticated_json_request(
                    "/spend/authorize",
                    json!({
                        "operation_key": key,
                        "account_id": agent.account_id,
                        "amount": amount,
                        "reason": "governed Gemini image",
                        "execution_scope": {
                            "schema_version": 2,
                            "provider": "provider:google:gemini-developer",
                            "executor": "executor:gongbu:image",
                            "capability": "capability:image:generate",
                            "billing_merchant": "merchant:google",
                            "model": model,
                            "image_size": image_size
                        }
                    }),
                ),
                &state,
            )
        };

        let flash = authorize(
            "gemini-flash-draft",
            "0.067",
            "gemini-3.1-flash-image",
            "1k",
        );
        assert_eq!(flash.body["decision"], "allow");
        assert!(flash.body["auth_token_id"].is_string());

        // A 1k Pro render is exactly USD 0.134: a human must approve it, and
        // until then there is no token Gongbu could resolve to call Google.
        let pro = authorize("gemini-pro-final", "0.134", "gemini-3-pro-image", "1k");
        assert_eq!(pro.status, 200);
        assert_eq!(pro.body["decision"], "needs_approval");
        assert_eq!(pro.body["approval"]["status"], "pending");
        assert!(pro.body["auth_token_id"].is_null());
        assert!(pro.body["budget_hold"].is_null());
        assert_eq!(
            pro.body["approval"]["review"]["execution_scope"]["model"],
            "gemini-3-pro-image"
        );

        // A 4k Pro render is USD 0.24: denied outright, never executable.
        let denied = authorize("gemini-pro-4k", "0.24", "gemini-3-pro-image", "4k");
        assert_eq!(denied.body["decision"], "deny");
        assert!(denied.body["auth_token_id"].is_null());
        assert!(denied.body["budget_hold"].is_null());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn authorization_replay_preserves_omitted_lease_profile_after_default_changes() {
        let (path, state, agent, authorization) =
            setup_executor_authorization("authorization-lease-restart");
        drop(state);

        let mut restarted =
            ServerState::new_with_db_path(&path).expect("server should reload authorized spend");
        restarted.lease_config.default_lease_profile = "new-default".to_string();

        let replay = authorize_spend(
            json!({
                "operation_key": authorization.operation_key,
                "account_id": agent.account_id,
                "amount": "5.00",
                "reason": "hubu-logo-demo",
                "merchant": "gongbu.image",
            })
            .to_string(),
            &restarted,
        )
        .expect("omitted lease profile should replay with the stored profile");
        assert_eq!(replay.decision_id, authorization.decision_id);
        assert_eq!(replay.auth_token_id, authorization.auth_token_id);
        assert_eq!(replay.lease_profile, authorization.lease_profile);

        let conflict = authorize_spend(
            json!({
                "operation_key": authorization.operation_key,
                "account_id": agent.account_id,
                "amount": "5.00",
                "reason": "hubu-logo-demo",
                "merchant": "gongbu.image",
                "lease_profile": "new-default",
            })
            .to_string(),
            &restarted,
        )
        .expect_err("an explicitly changed lease profile should still conflict");
        assert!(conflict
            .to_string()
            .contains("changed scope retry is unsafe"));

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spend_rejects_agent_id_anchor() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-agent-anchor-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let _user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": "conflicting-anchor-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register under initialized user");

        let missing_operation_key_error = spend(
            json!({
                "account_id": agent.account_id,
                "amount": "25.00",
                "reason": "missing operation key",
            })
            .to_string(),
            &state,
        )
        .expect_err("spend should require a platform operation key");
        assert!(missing_operation_key_error
            .to_string()
            .contains("spend operation_key is required"));

        let client_job_id_error = spend(
            json!({
                "job_id": "client-generated-job-id",
                "account_id": agent.account_id,
                "amount": "25.00",
                "reason": "client supplied canonical id",
            })
            .to_string(),
            &state,
        )
        .expect_err("authorization must reject a client-supplied job id");
        assert!(client_job_id_error
            .to_string()
            .contains("unknown field `job_id`"));

        let error = spend(
            json!({
                "operation_key": "agent-anchor-rejection-job",
                "agent_id": agent.agent_id,
                "amount": "25.00",
                "reason": "agent anchored purchase",
            })
            .to_string(),
            &state,
        )
        .expect_err("spend should reject agent id anchor");

        assert!(error.to_string().contains(
            "spend request must include account_id; agent_id is no longer accepted for spend"
        ));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn yaml_policy_add_and_agent_list_use_registered_user() {
        let path = std::env::temp_dir().join(format!("hubu-api-policy-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "username": "alice-example",
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": "yaml-policy-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");

        let agents =
            list_agents_for_scope(&state, &ReadScope::Owner, false).expect("agents should list");
        assert_eq!(agents.agents.len(), 1);
        assert_eq!(agents.agents[0].agent_id, agent.agent_id);
        assert_eq!(agents.agents[0].display_name, "yaml-policy-agent");
        assert_eq!(agents.agents[0].owner_user_id, user.user_id);
        assert_eq!(
            agents.agents[0].owner_username.as_deref(),
            Some("alice-example")
        );

        let policy = add_policy(
            json!({
                "policy_yaml": r#"
id: yaml_demo_policy
version: demo-1
owner_user_id: 00000000-0000-4000-8000-000000000000
default_effect: needs_approval
rules:
  - id: allow_small_yaml_spend
    effect: allow
    reason: yaml policy allowed this spend
    when:
      op: lte
      field: amount
      value:
        money_cents: 5000
"#,
            })
            .to_string(),
            &state,
        )
        .expect("yaml policy should be added");
        assert_eq!(policy.scope, "user_default");
        assert_eq!(policy.agent_id, None);
        assert!(policy.policy_id.starts_with("pol_"));
        assert_eq!(policy.declarative_key, "yaml_demo_policy");
        assert_eq!(policy.revision, 1);
        assert_eq!(policy.policy_version, "demo-1");

        let policies_response = route(authenticated_get_request("/policies"), &state);
        assert_eq!(policies_response.status, 200);
        let policies = policies_response.body["policies"]
            .as_array()
            .expect("policies should be an array");
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0]["scope"], "user_default");
        assert_eq!(policies[0]["agent_id"], Value::Null);
        assert_eq!(policies[0]["policy_id"], policy.policy_id);
        assert_eq!(policies[0]["declarative_key"], "yaml_demo_policy");
        assert_eq!(policies[0]["revision"], 1);
        assert_eq!(policies[0]["policy_version"], "demo-1");
        assert_eq!(policies[0]["default_decision"], "needs_approval");
        assert_eq!(policies[0]["rules"], 1);
        assert!(policies[0]["attached_at"].as_str().is_some());
        assert!(policies[0]["updated_at"].as_str().is_some());

        create_test_agent_budget(&state, &agents.agents[0].agent_id, 10_000);

        let spend = spend(
            json!({
                "operation_key": "yaml-policy-job",
                "account_id": agents.agents[0].account_id,
                "amount": "25.00",
                "reason": "yaml-backed policy spend",
            })
            .to_string(),
            &state,
        )
        .expect("spend should use yaml policy");
        assert_eq!(spend.decision, "allow");
        assert_eq!(
            spend
                .payment
                .expect("allowed spend should pay")
                .owner_user_id,
            user.user_id
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn yaml_policy_add_rejects_unsupported_cumulative_limit_fields() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-policy-unsupported-field-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let agent = register_agent(
            json!({
                "name": "unsupported-policy-field-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");

        let error = add_policy(
            json!({
                "agent_id": agent.agent_id,
                "policy_yaml": r#"
id: daily_limit_policy
version: demo-1
owner_user_id: 00000000-0000-4000-8000-000000000000
default_effect: needs_approval
daily_limit_cents: 5000
rules: []
"#,
            })
            .to_string(),
            &state,
        )
        .expect_err("unsupported cumulative policy field should fail");

        assert!(error.to_string().contains("failed to parse policy yaml"));
        assert!(error.to_string().contains("daily_limit_cents"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn policy_add_warns_about_sub_cent_amount_caps() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-policy-sub-cent-warning-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let yaml = |cap: &str| {
            format!(
                "id: cap_policy\nversion: v1\ndefault_effect: deny\nrules:\n  - id: cap\n    effect: allow\n    reason: cap\n    when:\n      op: lte\n      field: amount\n      value:\n        money: \"{cap}\"\n"
            )
        };
        let sub_cent =
            add_policy(json!({"policy_yaml": yaml("0.005")}).to_string(), &state).unwrap();
        assert_eq!(sub_cent.warnings.len(), 1);
        assert!(sub_cent.warnings[0].contains("finer than one cent"));
        let body = serde_json::to_value(&sub_cent).unwrap();
        assert!(body["warnings"].is_array());
        let whole = add_policy(
            json!({"policy_yaml": yaml("5.00"), "declarative_key": "whole"}).to_string(),
            &state,
        )
        .unwrap();
        assert!(whole.warnings.is_empty());
        assert!(serde_json::to_value(&whole)
            .unwrap()
            .get("warnings")
            .is_none());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn starter_policy_accepts_decimal_daily_limit_and_replays_exact_payload() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-policy-decimal-limit-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");

        let decimal = add_policy(json!({"daily_limit": "0.005"}).to_string(), &state).unwrap();
        let show = route(
            authenticated_get_request(&format!("/policies/show?policy_id={}", decimal.policy_id)),
            &state,
        );
        assert_eq!(show.status, 200);
        let rule = &show.body["policy"]["rules"][1];
        assert_eq!(rule["when"]["value"], json!({"money": "0.005"}));
        assert_eq!(
            rule["reason"],
            "amount is within the configured single-spend limit of USD 0.005"
        );

        // Reapplying the same exact limit preserves the immutable payload hash.
        let legacy = add_policy(
            json!({"daily_limit": "5.00", "declarative_key": "legacy"}).to_string(),
            &state,
        )
        .unwrap();
        let replay = add_policy(
            json!({
                "daily_limit": "5.00",
                "declarative_key": "legacy",
                "expected_hash": legacy.payload_hash,
            })
            .to_string(),
            &state,
        )
        .unwrap();
        assert!(!replay.changed);
        let show = route(
            authenticated_get_request(&format!("/policies/show?policy_id={}", legacy.policy_id)),
            &state,
        );
        let rule = &show.body["policy"]["rules"][1];
        assert_eq!(rule["when"]["value"], json!({"money": "5.00"}));
        assert_eq!(
            rule["reason"],
            "amount is within the configured single-spend limit of USD 5.00"
        );

        for (body, expected) in [
            (
                json!({"daily_limit": "5.00", "daily_limit_cents": 500}),
                "unknown field",
            ),
            (json!({"daily_limit": "0"}), "must be positive"),
            (
                json!({"daily_limit": "0.0000001"}),
                "at most 6 decimal places",
            ),
            (json!({}), "policy add requires `daily_limit`"),
        ] {
            let error = add_policy(body.to_string(), &state).unwrap_err();
            assert!(error.to_string().contains(expected), "{body}: {error}");
        }

        let error = add_policy(
            json!({
                "policy_yaml": "id: p\nversion: v1\ndefault_effect: deny\nrules:\n  - id: cap\n    effect: allow\n    reason: cap\n    when:\n      op: lte\n      field: amount\n      value:\n        money: 0.005\n",
            })
            .to_string(),
            &state,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("quote decimal amounts"),
            "{error}"
        );

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn policy_apply_show_export_history_diff_and_stale_write_are_safe() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-declarative-policy-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let yaml_v1 = r#"
id: review_policy
version: authored-v1
default_effect: needs_approval
rules: []
"#;
        let first = add_policy(
            json!({
                "policy_yaml": yaml_v1,
                "display_name": "Review policy",
                "source": "test",
            })
            .to_string(),
            &state,
        )
        .unwrap();
        assert!(first.changed);
        assert_eq!(first.revision, 1);

        let identical = add_policy(
            json!({
                "policy_yaml": yaml_v1,
                "display_name": "Review policy",
                "expected_revision": 1,
                "expected_hash": first.payload_hash,
            })
            .to_string(),
            &state,
        )
        .unwrap();
        assert!(!identical.changed);

        let yaml_v2 = r#"
id: review_policy
version: authored-v2
default_effect: deny
rules: []
"#;
        let second = add_policy(
            json!({
                "policy_yaml": yaml_v2,
                "display_name": "Renamed review policy",
                "expected_revision": 1,
            })
            .to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(second.policy_id, first.policy_id);
        assert_eq!(second.revision, 2);

        let stale = add_policy(
            json!({
                "policy_yaml": yaml_v1,
                "display_name": "Stale name",
                "expected_revision": 1,
            })
            .to_string(),
            &state,
        );
        assert!(stale
            .unwrap_err()
            .to_string()
            .contains("compare-and-set failed"));

        let show = route(
            authenticated_get_request(&format!("/policies/show?policy_id={}", first.policy_id)),
            &state,
        );
        assert_eq!(show.status, 200);
        assert_eq!(show.body["revision"], 2);
        assert_eq!(show.body["display_name"], "Renamed review policy");
        assert_eq!(show.body["policy"]["default_effect"], "deny");
        assert_eq!(show.body["assignments"][0]["scope"], "user_default");

        let export = route(
            authenticated_get_request(&format!("/policies/export?policy_id={}", first.policy_id)),
            &state,
        );
        assert_eq!(export.status, 200);
        let exported_yaml = export.body["policy_yaml"].as_str().unwrap();
        assert!(exported_yaml.contains("default_effect: deny"));
        let reloaded = Policy::from_yaml_str(exported_yaml).expect("export reloads");
        assert_eq!(
            serde_json::to_value(&reloaded).unwrap(),
            show.body["policy"]
        );

        let history = route(
            authenticated_get_request(&format!("/policies/history?policy_id={}", first.policy_id)),
            &state,
        );
        assert_eq!(history.body["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(history.body["audit"].as_array().unwrap().len(), 2);
        assert_eq!(history.body["audit"][1]["old_hash"], first.payload_hash);

        let diff = route(
            authenticated_get_request(&format!(
                "/policies/diff?policy_id={}&from_revision=1&to_revision=2",
                first.policy_id
            )),
            &state,
        );
        assert_eq!(diff.status, 200);
        assert!(diff.body["changed_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == "default_effect"));

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn policy_revision_refreshes_every_cached_assignment_without_restart() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-shared-policy-cache-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let first_agent = register_agent(
            json!({
                "name": "shared-policy-agent-one",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("first agent should register");
        let second_agent = register_agent(
            json!({
                "name": "shared-policy-agent-two",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("second agent should register");
        let yaml_v1 = r#"
id: shared_policy
version: authored-v1
default_effect: allow
rules: []
"#;

        let first = add_policy(
            json!({
                "agent_id": first_agent.agent_id,
                "policy_yaml": yaml_v1,
            })
            .to_string(),
            &state,
        )
        .expect("shared policy should attach to first agent");
        let second = add_policy(
            json!({
                "agent_id": second_agent.agent_id,
                "policy_yaml": yaml_v1,
                "expected_revision": 1,
            })
            .to_string(),
            &state,
        )
        .expect("shared policy should attach to second agent");
        assert_eq!(second.policy_id, first.policy_id);

        let revised = add_policy(
            json!({
                "agent_id": first_agent.agent_id,
                "policy_yaml": r#"
id: shared_policy
version: authored-v2
default_effect: deny
rules: []
"#,
                "expected_revision": 1,
            })
            .to_string(),
            &state,
        )
        .expect("shared policy revision should apply");
        assert_eq!(revised.revision, 2);

        create_test_agent_budget(&state, &first_agent.agent_id, 10_000);
        create_test_agent_budget(&state, &second_agent.agent_id, 10_000);
        for (operation_key, account_id) in [
            ("shared-policy-first-agent", first_agent.account_id),
            ("shared-policy-second-agent", second_agent.account_id),
        ] {
            let response = spend(
                json!({
                    "operation_key": operation_key,
                    "account_id": account_id,
                    "amount": "10.00",
                    "reason": "evaluate revised shared policy",
                })
                .to_string(),
                &state,
            )
            .expect("revised shared policy should evaluate");
            assert_eq!(response.decision, "deny");
            assert!(response.payment.is_none());
        }

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_mock_payment_releases_reserved_budget() {
        let path = std::env::temp_dir().join(format!("hubu-api-failed-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": "failed-payment-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register under initialized user");

        add_policy(
            json!({
                "agent_id": agent.agent_id,
                "daily_limit": "50.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should be added under initialized user");

        create_test_agent_budget(&state, &agent.agent_id, 10_000);

        let spend = spend(
            json!({
                "operation_key": "failed-payment-job",
                "account_id": agent.account_id,
                "amount": "15.00",
                "reason": "failed test purchase",
                "merchant": "fail",
            })
            .to_string(),
            &state,
        )
        .expect("allowed spend should submit a failed mock payment");

        let payment = spend.payment.expect("allowed spend should attempt payment");
        assert_eq!(payment.status, "failed");
        assert_eq!(payment.owner_user_id, user.user_id);
        assert!(payment.failure_reason.is_some());

        let budget_hold = spend
            .budget_hold
            .expect("allowed spend should reserve and release budget");
        assert_eq!(budget_hold.status, "released");
        assert_eq!(budget_hold.consumed_amount.whole_cents(), 0);
        assert_eq!(budget_hold.frozen_amount.whole_cents(), 0);
        assert_eq!(budget_hold.remaining_amount.whole_cents(), 10_000);

        let ledger = list_ledger(&state, &ReadScope::Owner).expect("ledger should list");
        assert!(ledger.transactions.is_empty());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn over_budget_spend_returns_structured_denial_response() {
        let path =
            std::env::temp_dir().join(format!("hubu-api-over-budget-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        let _user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": "over-budget-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register under initialized user");

        add_policy(
            json!({
                "agent_id": agent.agent_id,
                "daily_limit": "50.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should allow the attempted spend");

        create_test_agent_budget(&state, &agent.agent_id, 1_000);

        let response = route(
            authenticated_json_request(
                "/spend",
                json!({
                    "operation_key": "over-budget-job",
                    "account_id": agent.account_id,
                    "amount": "25.00",
                    "reason": "over budget purchase",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );

        assert_eq!(response.status, 200);
        assert_eq!(response.body["operation_key"], "over-budget-job");
        assert_eq!(response.body["decision"], "deny");
        assert_eq!(response.body["auth_token_id"], Value::Null);
        assert_eq!(response.body["budget_hold"], Value::Null);
        assert_eq!(response.body["payment"], Value::Null);
        assert!(response.body["reasons"]
            .as_array()
            .expect("reasons should be an array")
            .iter()
            .any(|reason| reason == "budget does not have enough remaining balance"));
        assert_eq!(response.body["revision"], 1);
        assert_eq!(
            response.body["retry_guidance"]["action"],
            "reuse_operation_key"
        );
        assert_eq!(
            response.body["retry_guidance"]["operation_key"],
            "over-budget-job"
        );
        assert_eq!(
            response.body["attempt_history"][0]["final_decision"],
            "denied"
        );

        let original_decision_id = response.body["decision_id"].clone();
        let corrected = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({
                    "operation_key": "over-budget-job",
                    "account_id": agent.account_id,
                    "amount": "5.00",
                    "reason": "corrected affordable purchase",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );
        assert_eq!(corrected.status, 200);
        assert_eq!(corrected.body["decision"], "allow");
        assert_eq!(corrected.body["revision"], 2);
        assert_eq!(
            corrected.body["attempt_history"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            corrected.body["attempt_history"][0]["final_decision"],
            "denied"
        );
        assert_eq!(
            corrected.body["attempt_history"][1]["final_decision"],
            "allowed"
        );

        let historical_replay = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({
                    "operation_key": "over-budget-job",
                    "account_id": agent.account_id,
                    "amount": "25.00",
                    "reason": "over budget purchase",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );
        assert_eq!(historical_replay.status, 200);
        assert_eq!(historical_replay.body["decision_id"], original_decision_id);
        assert_eq!(historical_replay.body["revision"], 1);
        assert_eq!(historical_replay.body["idempotent_replay"], true);
        assert_eq!(
            historical_replay.body["retry_guidance"]["action"],
            "replay_exactly"
        );

        let blocked = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({
                    "operation_key": "over-budget-job",
                    "account_id": agent.account_id,
                    "amount": "4.00",
                    "reason": "third changed scope",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );
        assert_eq!(blocked.status, 409);
        assert_eq!(
            blocked.body["retry_guidance"]["action"],
            "create_new_operation"
        );
        assert_eq!(
            blocked.body["retry_guidance"]["operation_key"],
            "over-budget-job"
        );

        let budgets = list_budgets(&state, false).expect("budgets should list");
        assert_eq!(budgets.budgets[0].remaining_amount.whole_cents(), 500);
        assert_eq!(budgets.budgets[0].frozen_amount.whole_cents(), 500);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spend_admission_uses_the_same_half_open_budget_boundary() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-spend-budget-boundary-{}.sqlite",
            UserId::new()
        ));
        let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let agent = register_agent(
            json!({
                "name": "budget-boundary-agent",
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");
        add_policy(
            json!({
                "agent_id": agent.agent_id,
                "daily_limit": "50.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should allow the attempted spends");

        let starting_at = Utc::now() + Duration::days(1);
        let ending_before = starting_at + Duration::hours(1);
        create_budget(
            json!({
                "agent_id": agent.agent_id,
                "amount": "50.00",
                "starting_at": starting_at.to_rfc3339(),
                "ending_before": ending_before.to_rfc3339(),
            })
            .to_string(),
            &state,
        )
        .expect("scheduled budget should be created");

        let spend_request = |operation_key: &str| {
            json!({
                "operation_key": operation_key,
                "account_id": agent.account_id,
                "amount": "1.00",
                "reason": "budget boundary purchase",
                "merchant": "Acme Cafe",
            })
            .to_string()
        };
        let before = authorize_spend_at(
            spend_request("budget-boundary-before"),
            &state,
            starting_at - Duration::nanoseconds(1),
            None,
        )
        .expect("scheduled budget should return a structured denial");
        assert_eq!(before.decision, "deny");
        assert!(before.budget_hold.is_none());
        assert!(before
            .reasons
            .iter()
            .any(|reason| reason == "no active USD budget found for agent"));

        let at_start = authorize_spend_at(
            spend_request("budget-boundary-start"),
            &state,
            starting_at,
            None,
        )
        .expect("budget should admit a spend at its inclusive start");
        assert_eq!(at_start.decision, "allow");
        assert!(at_start.budget_hold.is_some());

        let at_end = authorize_spend_at(
            spend_request("budget-boundary-end"),
            &state,
            ending_before,
            None,
        )
        .expect("expired budget should return a structured denial");
        assert_eq!(at_end.decision, "deny");
        assert!(at_end.budget_hold.is_none());
        assert!(at_end
            .reasons
            .iter()
            .any(|reason| reason == "no active USD budget found for agent"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn pending_exact_replay_returns_stable_structured_guidance() {
        let (path, state, agent, _) = setup_executor_authorization("pending-exact-shape");
        let user = authenticated_user_context(&state).unwrap();
        let request = SpendHttpRequest {
            operation_key: Some("pending-exact-operation".to_string()),
            agent_id: None,
            account_id: Some(agent.account_id.clone()),
            amount: Some("1.00".into()),
            currency: None,
            reason: "pending exact request".to_string(),
            task_id: FieldPresence::Missing,
            merchant: Some("Acme Cafe".to_string()),
            execution_scope: None,
            lease_profile: None,
        };
        let account = resolve_agent_account_for_spend(&request, &user, &state).unwrap();
        let spend_request = hubu_core::spend::SpendRequest {
            amount: request.amount.as_deref().unwrap().parse().unwrap(),
            currency: Currency::Usd,
            owner_user_id: user.user_id.clone(),
            agent_id: account.agent_id,
            agent_account_id: account.id,
            merchant: request.merchant.clone(),
            execution_scope: Some(legacy_execution_scope("Acme Cafe")),
            category: None,
            task_id: Some(request.reason.clone()),
            reason: request.reason.clone(),
            lease_profile: "default".to_string(),
        };
        state
            .governance
            .lock()
            .unwrap()
            .admit_spend_attempt(
                &user.user_id,
                "pending-exact-operation",
                &spend_request,
                "test:interrupted",
                Utc::now(),
            )
            .unwrap();

        let response = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({
                    "operation_key": "pending-exact-operation",
                    "account_id": agent.account_id,
                    "amount": "1.00",
                    "reason": "pending exact request",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );
        assert_eq!(response.status, 409);
        assert_eq!(response.body["retry_guidance"]["action"], "replay_exactly");
        assert_eq!(
            response.body["retry_guidance"]["operation_key"],
            "pending-exact-operation"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn pending_approval_blocks_changed_scope() {
        let (path, state, agent, _) = setup_executor_authorization("pending-approval-scope");
        let pending = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({
                    "operation_key": "pending-approval-operation",
                    "account_id": agent.account_id,
                    "amount": "6.00",
                    "reason": "requires human approval",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );
        assert_eq!(pending.status, 200);
        assert_eq!(pending.body["decision"], "needs_approval");
        assert_eq!(
            pending.body["attempt_history"][0]["final_decision"],
            "pending_approval"
        );
        assert_eq!(pending.body["retry_guidance"]["action"], "replay_exactly");

        let changed = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({
                    "operation_key": "pending-approval-operation",
                    "account_id": agent.account_id,
                    "amount": "4.00",
                    "reason": "changed while approval pending",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );
        assert_eq!(changed.status, 409);
        assert_eq!(
            changed.body["retry_guidance"]["action"],
            "create_new_operation"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn pending_approval_can_be_approved_replayed_and_recovered_after_restart() {
        let (path, state, agent, pending) = setup_pending_approval("approval-resume");
        assert_eq!(pending.body["decision"], "needs_approval");
        assert_eq!(pending.body["approval"]["status"], "pending");
        assert!(pending.body["auth_token_id"].is_null());
        assert!(pending.body["budget_hold"].is_null());
        assert_eq!(
            test_amount_units(&pending.body["approval"]["review"]["amount"]),
            6000000
        );
        assert_eq!(
            pending.body["approval"]["review"]["account_id"],
            agent.account_id
        );
        let approval_request_id = pending.body["approval"]["approval_request_id"]
            .as_str()
            .unwrap()
            .to_string();

        let pending_events = assert_human_approval_lifecycle(&state, &approval_request_id, None);
        let snapshot = route(
            authenticated_get_request(&format!(
                "/spend/approval?approval_request_id={approval_request_id}"
            )),
            &state,
        );
        assert_eq!(snapshot.status, 200);
        assert_eq!(snapshot.body["status"], "pending");
        assert_eq!(
            human_approval_lifecycle_events(&state, &approval_request_id),
            pending_events
        );
        drop(state);
        let state = ServerState::new_with_db_path(&path).unwrap();
        assert_eq!(
            human_approval_lifecycle_events(&state, &approval_request_id),
            pending_events
        );
        let recovered_pending = route(
            authenticated_get_request(&format!(
                "/spend/approval?approval_request_id={approval_request_id}"
            )),
            &state,
        );
        assert_eq!(recovered_pending.body["status"], "pending");

        let approved = route(
            approval_json_request(json!({
                "approval_request_id": approval_request_id,
                "decision": "approve",
            })),
            &state,
        );
        assert_eq!(approved.status, 200);
        assert_eq!(approved.body["decision"], "allow");
        assert_eq!(approved.body["approval"]["status"], "approved");
        assert!(approved.body["auth_token_id"].is_string());
        assert_eq!(
            test_amount_units(&approved.body["budget_hold"]["amount"]),
            6000000
        );
        let auth_token_id = approved.body["auth_token_id"].clone();
        let approved_events =
            assert_human_approval_lifecycle(&state, &approval_request_id, Some("approved"));
        assert_eq!(&approved_events[..pending_events.len()], pending_events);

        let replay = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({
                    "operation_key": "approval-resume-operation",
                    "account_id": agent.account_id,
                    "amount": "6.00",
                    "reason": "requires human approval",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );
        assert_eq!(replay.status, 200);
        assert_eq!(replay.body["decision"], "allow");
        assert_eq!(replay.body["approval"]["status"], "approved");
        assert_eq!(replay.body["auth_token_id"], auth_token_id);
        assert_eq!(replay.body["idempotent_replay"], true);
        let matching = route(
            approval_json_request(
                json!({"approval_request_id": approval_request_id, "decision": "approve"}),
            ),
            &state,
        );
        assert_eq!(matching.status, 200);
        assert_eq!(matching.body["auth_token_id"], auth_token_id);
        assert_eq!(matching.body["idempotent_replay"], true);
        let conflict = route(
            approval_json_request(
                json!({"approval_request_id": approval_request_id, "decision": "deny"}),
            ),
            &state,
        );
        assert_eq!(conflict.status, 400);
        assert!(conflict.body["error"]
            .as_str()
            .unwrap()
            .contains("already approved"));
        assert_eq!(
            human_approval_lifecycle_events(&state, &approval_request_id),
            approved_events
        );

        drop(state);
        let restarted = ServerState::new_with_db_path(&path).unwrap();
        let recovered = route(
            authenticated_get_request(&format!(
                "/spend/approval?approval_request_id={approval_request_id}"
            )),
            &restarted,
        );
        assert_eq!(recovered.status, 200);
        assert_eq!(recovered.body["status"], "approved");
        assert_eq!(
            human_approval_lifecycle_events(&restarted, &approval_request_id),
            approved_events
        );

        let executor = route(
            authenticated_json_request(
                "/spend/executor/resolve",
                json!({"spend_auth_token_id": auth_token_id}),
            ),
            &restarted,
        );
        assert_eq!(executor.status, 200);
        assert_eq!(executor.body["status"], "available");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn approved_submit_replay_returns_allow_and_settles_once() {
        let (path, state, agent, pending) = setup_pending_approval_with_lease_config(
            "approval-submit-resume",
            LeaseConfig::default(),
            "/spend",
        );
        assert_eq!(pending.body["decision"], "needs_approval");
        assert_eq!(pending.body["approval"]["status"], "pending");
        assert!(pending.body["payment"].is_null());
        assert!(list_ledger(&state, &ReadScope::Owner)
            .expect("pending spend should leave the ledger readable")
            .transactions
            .is_empty());

        let approval_request_id = pending.body["approval"]["approval_request_id"]
            .as_str()
            .unwrap()
            .to_string();
        let approved = route(
            approval_json_request(json!({
                "approval_request_id": approval_request_id,
                "decision": "approve",
            })),
            &state,
        );
        assert_eq!(approved.status, 200);
        assert_eq!(approved.body["decision"], "allow");
        assert_eq!(approved.body["approval"]["status"], "approved");

        let request = json!({
            "operation_key": "approval-submit-resume-operation",
            "account_id": agent.account_id,
            "amount": "6.00",
            "reason": "requires human approval",
            "merchant": "Acme Cafe",
        });
        let resumed = route(
            authenticated_json_request("/spend", request.clone()),
            &state,
        );
        assert_eq!(resumed.status, 200);
        assert_eq!(resumed.body["decision"], "allow");
        assert_eq!(resumed.body["approval"]["status"], "approved");
        assert_eq!(resumed.body["payment"]["status"], "succeeded");
        assert_eq!(resumed.body["idempotent_replay"], true);
        assert!(resumed.body["approval"]["review"]["policy_summary"]
            .as_str()
            .expect("approved replay should retain its policy summary")
            .contains("needs_approval"));
        let payment_id = resumed.body["payment"]["payment_id"].clone();

        let replay = route(authenticated_json_request("/spend", request), &state);
        assert_eq!(replay.status, 200);
        assert_eq!(replay.body["decision"], "allow");
        assert_eq!(replay.body["approval"]["status"], "approved");
        assert_eq!(replay.body["payment"]["status"], "succeeded");
        assert_eq!(replay.body["payment"]["payment_id"], payment_id);
        assert_eq!(replay.body["idempotent_replay"], true);

        let ledger = list_ledger(&state, &ReadScope::Owner)
            .expect("settled spend should list its ledger entry");
        assert_eq!(ledger.transactions.len(), 1);
        let payment_attempts = state
            .payment_attempts
            .lock()
            .expect("payment attempt store lock should not be poisoned")
            .list_payment_attempts()
            .expect("payment attempts should list");
        assert_eq!(payment_attempts.len(), 1);
        assert_eq!(payment_attempts[0].status, PaymentStatus::Succeeded);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn approved_submit_replay_returns_stable_failed_payment_once() {
        let (path, state, agent, pending) = setup_pending_approval_with_lease_config_and_merchant(
            "approval-submit-failed",
            LeaseConfig::default(),
            "/spend",
            "fail",
        );
        assert_eq!(pending.body["decision"], "needs_approval");
        assert_eq!(pending.body["approval"]["status"], "pending");
        assert!(pending.body["payment"].is_null());

        let approval_request_id = pending.body["approval"]["approval_request_id"]
            .as_str()
            .unwrap()
            .to_string();
        let approved = route(
            approval_json_request(json!({
                "approval_request_id": approval_request_id,
                "decision": "approve",
            })),
            &state,
        );
        assert_eq!(approved.status, 200);
        assert_eq!(approved.body["decision"], "allow");
        assert_eq!(approved.body["approval"]["status"], "approved");

        let request = json!({
            "operation_key": "approval-submit-failed-operation",
            "account_id": agent.account_id,
            "amount": "6.00",
            "reason": "requires human approval",
            "merchant": "fail",
        });
        let resumed = route(
            authenticated_json_request("/spend", request.clone()),
            &state,
        );
        assert_eq!(resumed.status, 200);
        assert_eq!(resumed.body["decision"], "allow");
        assert_eq!(resumed.body["approval"]["status"], "approved");
        assert_eq!(resumed.body["payment"]["status"], "failed");
        assert_eq!(
            resumed.body["payment"]["failure_reason"],
            "mock rail declined merchant"
        );
        assert!(resumed.body["payment"]["ledger_transaction_id"].is_null());
        assert_eq!(resumed.body["budget_hold"]["status"], "released");
        assert_eq!(resumed.body["idempotent_replay"], true);
        let payment_id = resumed.body["payment"]["payment_id"].clone();

        let replay = route(authenticated_json_request("/spend", request), &state);
        assert_eq!(replay.status, 200);
        assert_eq!(replay.body["decision"], "allow");
        assert_eq!(replay.body["approval"]["status"], "approved");
        assert_eq!(replay.body["payment"]["status"], "failed");
        assert_eq!(replay.body["payment"]["payment_id"], payment_id);
        assert_eq!(
            replay.body["payment"]["failure_reason"],
            "mock rail declined merchant"
        );
        assert!(replay.body["payment"]["ledger_transaction_id"].is_null());
        assert_eq!(replay.body["budget_hold"]["status"], "released");
        assert_eq!(replay.body["idempotent_replay"], true);

        assert!(list_ledger(&state, &ReadScope::Owner)
            .expect("failed payment should leave the ledger readable")
            .transactions
            .is_empty());
        let payment_attempts = state
            .payment_attempts
            .lock()
            .expect("payment attempt store lock should not be poisoned")
            .list_payment_attempts()
            .expect("payment attempts should list");
        assert_eq!(payment_attempts.len(), 1);
        assert_eq!(payment_attempts[0].status, PaymentStatus::Failed);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn expired_approved_submit_replay_returns_machine_readable_terminal_error() {
        let lease_config = LeaseConfig {
            authorization_ttl_seconds: 1,
            ..LeaseConfig::default()
        };
        let (path, state, agent, pending) = setup_pending_approval_with_lease_config(
            "approval-expired-submit",
            lease_config,
            "/spend",
        );
        let approval_request_id = pending.body["approval"]["approval_request_id"]
            .as_str()
            .unwrap()
            .to_string();

        let approved = route(
            approval_json_request(json!({
                "approval_request_id": approval_request_id,
                "decision": "approve",
            })),
            &state,
        );
        assert_eq!(approved.status, 200);
        assert_eq!(approved.body["decision"], "allow");
        let expires_at = DateTime::parse_from_rfc3339(
            approved.body["authorization_expires_at"].as_str().unwrap(),
        )
        .unwrap()
        .with_timezone(&Utc);
        let wait_deadline = Instant::now() + StdDuration::from_secs(3);
        while Utc::now() <= expires_at {
            assert!(
                Instant::now() < wait_deadline,
                "authorization did not expire within the test deadline"
            );
            std::thread::sleep(StdDuration::from_millis(10));
        }

        let replay = route(
            authenticated_json_request(
                "/spend",
                json!({
                    "operation_key": "approval-expired-submit-operation",
                    "account_id": agent.account_id,
                    "amount": "6.00",
                    "reason": "requires human approval",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );

        assert_eq!(replay.status, 400);
        assert_eq!(
            replay.body["error"],
            "spend authorization rejected payment request: spend auth token is expired"
        );
        assert_eq!(
            replay.body["error_code"],
            SPEND_AUTH_TOKEN_EXPIRED_ERROR_CODE
        );
        assert!(replay.body["retry_guidance"].is_null());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spend_auth_expiry_code_requires_the_typed_payment_rejection() {
        let expired_reason = hubu_core::spend::SpendError::ExpiredSpendAuthToken.to_string();
        let typed = anyhow::Error::new(SpendApprovalError::Payment(
            PaymentError::AuthorizationRejected {
                reason: expired_reason.clone(),
            },
        ));
        assert_eq!(
            spend_http_error_code(&typed),
            Some(SPEND_AUTH_TOKEN_EXPIRED_ERROR_CODE)
        );

        let lookalike = anyhow!("spend authorization rejected payment request: {expired_reason}");
        assert_eq!(spend_http_error_code(&lookalike), None);

        let other_payment_rejection = anyhow::Error::new(SpendApprovalError::Payment(
            PaymentError::AuthorizationRejected {
                reason: "spend auth token has already been used".to_string(),
            },
        ));
        assert_eq!(spend_http_error_code(&other_payment_rejection), None);

        let direct_expiry = anyhow::Error::new(SpendApprovalError::Spend(
            hubu_core::spend::SpendError::ExpiredSpendAuthToken,
        ));
        assert_eq!(spend_http_error_code(&direct_expiry), None);
    }

    #[test]
    fn concurrent_matching_approvals_reuse_one_token_and_hold() {
        let (path, state, _agent, pending) = setup_pending_approval("approval-concurrent");
        let approval_request_id = pending.body["approval"]["approval_request_id"]
            .as_str()
            .unwrap()
            .to_string();
        let state = Arc::new(state);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut workers = Vec::new();

        for _ in 0..2 {
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            let approval_request_id = approval_request_id.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                route(
                    approval_json_request(json!({
                        "approval_request_id": approval_request_id,
                        "decision": "approve",
                    })),
                    &state,
                )
            }));
        }

        let responses = workers
            .into_iter()
            .map(|worker| worker.join().expect("approval worker should finish"))
            .collect::<Vec<_>>();
        assert!(responses.iter().all(|response| response.status == 200));
        assert_eq!(
            responses[0].body["auth_token_id"],
            responses[1].body["auth_token_id"]
        );
        assert_eq!(
            responses[0].body["budget_hold"]["id"],
            responses[1].body["budget_hold"]["id"]
        );
        assert!(responses
            .iter()
            .any(|response| response.body["idempotent_replay"] == true));

        assert_human_approval_lifecycle(&state, &approval_request_id, Some("approved"));
        drop(state);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn executor_spend_token_cannot_resolve_human_approval() {
        let (path, state, agent, pending) = setup_pending_approval("approval-auth-boundary");
        let approval_request_id = pending.body["approval"]["approval_request_id"]
            .as_str()
            .unwrap();
        let executor_authorization = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({
                    "operation_key": "approval-auth-boundary-executor-operation",
                    "account_id": agent.account_id,
                    "amount": "1.00",
                    "reason": "executor-scoped credential",
                    "merchant": "Acme Cafe",
                }),
            ),
            &state,
        );
        assert_eq!(executor_authorization.status, 200);
        let executor_token = executor_authorization.body["auth_token_id"]
            .as_str()
            .unwrap();
        let mut request = public_request("POST", "/spend/approval/resolve");
        request.headers.insert(
            "authorization".to_string(),
            format!("Bearer {executor_token}"),
        );
        request
            .headers
            .insert("content-type".to_string(), "application/json".to_string());
        request.body = json!({
            "approval_request_id": approval_request_id,
            "decision": "approve",
        })
        .to_string();

        let pending_events = assert_human_approval_lifecycle(&state, approval_request_id, None);
        let response = route(request, &state);
        assert_eq!(response.status, 401);
        assert_eq!(response.body["error"], "invalid authorization bearer token");
        assert_eq!(
            human_approval_lifecycle_events(&state, approval_request_id),
            pending_events
        );
        std::fs::remove_file(path).ok();
    }

    fn deny_presence(state: &ServerState) {
        state.presence.set_provider(Arc::new(
            owner_presence::FixtureProvider::parse("deny").unwrap(),
        ));
    }

    #[test]
    fn owner_bearer_alone_cannot_approve_without_confirmation() {
        let (path, state, _agent, pending) = setup_pending_approval("approval-owner-boundary");
        let approval_request_id = pending.body["approval"]["approval_request_id"]
            .as_str()
            .unwrap();
        let approve = || {
            authenticated_json_request(
                "/spend/approval/resolve",
                json!({
                    "approval_request_id": approval_request_id,
                    "decision": "approve",
                }),
            )
        };

        let pending_events = assert_human_approval_lifecycle(&state, approval_request_id, None);
        let mut no_prompt = approve();
        no_prompt.headers.insert(
            owner_presence::NO_PROMPT_HEADER.to_string(),
            "1".to_string(),
        );
        let response = route(no_prompt, &state);
        assert_eq!(response.status, 403);
        assert_eq!(
            response.body["error_code"],
            OWNER_PRESENCE_REQUIRED_ERROR_CODE
        );

        // The retired approval capability carries no authority any more.
        // The retired approval capability carries no authority any more. A
        // timeout leaves the request pending.
        state.presence.set_provider(Arc::new(
            owner_presence::FixtureProvider::parse("timeout").unwrap(),
        ));
        let mut with_capability = approve();
        with_capability.headers.insert(
            APPROVAL_CAPABILITY_HEADER.to_string(),
            TEST_APPROVAL_TOKEN.to_string(),
        );
        let response = route(with_capability, &state);
        assert_eq!(response.status, 403);
        assert_eq!(response.body["error_code"], "owner_presence_timeout");
        assert_eq!(response.body["approval_status"], "pending");
        assert_eq!(
            human_approval_lifecycle_events(&state, approval_request_id),
            pending_events
        );

        // Deny closes the request (owner decision, 2026-11-19).
        deny_presence(&state);
        let in_window = approve();
        let response = route(in_window, &state);
        assert_eq!(response.status, 403);
        assert_eq!(response.body["error_code"], "owner_presence_denied");
        assert_eq!(response.body["approval_status"], "denied");
        assert_human_approval_lifecycle(&state, approval_request_id, Some("declined"));

        // A closed request is never prompted again.
        state.presence.set_provider(Arc::new(
            owner_presence::FixtureProvider::parse("confirm").unwrap(),
        ));
        let again = route(approve(), &state);
        assert!(again.status >= 400, "{}", again.body);
        assert!(again.body["auth_token_id"].is_null());

        let records = route(
            authenticated_get_request("/governance/owner-presence"),
            &state,
        );
        assert_eq!(records.status, 200);
        let records = records.body["records"].as_array().unwrap().clone();
        let outcomes = records
            .iter()
            .map(|record| record["outcome"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(outcomes, vec!["denied", "timed_out"]);
        assert!(records
            .iter()
            .all(|record| record["action"] == "spend.approval.approve"
                && record["reason"].as_str().unwrap()
                    == "get your approval for approval-owner-boundary-agent to spend up to 6.00 USD on AcmeCafe"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn denial_is_idempotent_and_conflicting_approval_is_rejected() {
        let (path, state, _agent, pending) = setup_pending_approval("approval-deny");
        let approval_request_id = pending.body["approval"]["approval_request_id"]
            .as_str()
            .unwrap()
            .to_string();
        let pending_events = assert_human_approval_lifecycle(&state, &approval_request_id, None);
        let body = json!({
            "approval_request_id": approval_request_id,
            "decision": "deny",
        });

        let denied = route(approval_json_request(body.clone()), &state);
        assert_eq!(denied.status, 200);
        assert_eq!(denied.body["decision"], "deny");
        assert_eq!(denied.body["approval"]["status"], "denied");
        assert!(denied.body["auth_token_id"].is_null());
        assert!(denied.body["budget_hold"].is_null());
        let declined_events =
            assert_human_approval_lifecycle(&state, &approval_request_id, Some("declined"));
        assert_eq!(&declined_events[..pending_events.len()], pending_events);

        let replay = route(approval_json_request(body), &state);
        assert_eq!(replay.status, 200);
        assert_eq!(replay.body["approval"]["status"], "denied");
        assert_eq!(replay.body["idempotent_replay"], true);

        let conflict = route(
            approval_json_request(json!({
                "approval_request_id": approval_request_id,
                "decision": "approve",
            })),
            &state,
        );
        assert_eq!(conflict.status, 400);
        assert!(conflict.body["error"]
            .as_str()
            .unwrap()
            .contains("already denied"));
        assert_eq!(
            human_approval_lifecycle_events(&state, &approval_request_id),
            declined_events
        );
        drop(state);
        let restarted = ServerState::new_with_db_path(&path).unwrap();
        let recovered = route(
            authenticated_get_request(&format!(
                "/spend/approval?approval_request_id={approval_request_id}"
            )),
            &restarted,
        );
        assert_eq!(recovered.status, 200);
        assert_eq!(recovered.body["status"], "denied");
        let replay = route(
            approval_json_request(
                json!({"approval_request_id": approval_request_id, "decision": "deny"}),
            ),
            &restarted,
        );
        assert_eq!(replay.status, 200);
        assert_eq!(replay.body["idempotent_replay"], true);
        assert_eq!(
            human_approval_lifecycle_events(&restarted, &approval_request_id),
            declined_events
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn approval_budget_failure_remains_pending_without_lifecycle_resolution() {
        for revoke in [false, true] {
            let name = if revoke {
                "approval-revoked-budget"
            } else {
                "approval-insufficient-budget"
            };
            let (path, state, _agent, pending) = setup_pending_approval(name);
            let id = pending.body["approval"]["approval_request_id"]
                .as_str()
                .unwrap();
            let pending_events = assert_human_approval_lifecycle(&state, id, None);
            let budget_id = list_budgets(&state, false).unwrap().budgets[0]
                .budget_id
                .clone();
            let changed = if revoke {
                route(
                    authenticated_json_request("/budgets/revoke", json!({"budget_id": budget_id})),
                    &state,
                )
            } else {
                route(
                    authenticated_json_request(
                        &format!("/budgets/{budget_id}/versions"),
                        json!({"amount_limit": "5.00", "expected_revision": 1}),
                    ),
                    &state,
                )
            };
            assert_eq!(changed.status, 200, "{}", changed.body);
            let failed = route(
                approval_json_request(json!({"approval_request_id": id, "decision": "approve"})),
                &state,
            );
            assert_eq!(failed.status, 400, "{}", failed.body);
            assert_eq!(human_approval_lifecycle_events(&state, id), pending_events);
            {
                let governance = state.governance.lock().unwrap();
                assert!(governance.load_spend_auth_tokens().unwrap().is_empty());
                assert!(governance.load_budget_holds().unwrap().is_empty());
            }
            let still_pending = route(
                authenticated_get_request(&format!("/spend/approval?approval_request_id={id}")),
                &state,
            );
            assert_eq!(still_pending.body["status"], "pending");
            drop(state);
            let restarted = ServerState::new_with_db_path(&path).unwrap();
            assert_eq!(
                human_approval_lifecycle_events(&restarted, id),
                pending_events
            );
            let still_pending = route(
                authenticated_get_request(&format!("/spend/approval?approval_request_id={id}")),
                &restarted,
            );
            assert_eq!(still_pending.body["status"], "pending");
            if !revoke {
                let changed = route(
                    authenticated_json_request(
                        &format!("/budgets/{budget_id}/versions"),
                        json!({"amount_limit": "10.00", "expected_revision": 2}),
                    ),
                    &restarted,
                );
                assert_eq!(changed.status, 200, "{}", changed.body);
                let approved = route(
                    approval_json_request(
                        json!({"approval_request_id": id, "decision": "approve"}),
                    ),
                    &restarted,
                );
                assert_eq!(approved.status, 200, "{}", approved.body);
                assert_human_approval_lifecycle(&restarted, id, Some("approved"));
            }
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn human_approval_lifecycle_insert_failure_rolls_back_resolution() {
        for decision in ["approve", "deny"] {
            let (path, state, _agent, pending) =
                setup_pending_approval(&format!("approval-lifecycle-rollback-{decision}"));
            let id = pending.body["approval"]["approval_request_id"]
                .as_str()
                .unwrap();
            let pending_events = assert_human_approval_lifecycle(&state, id, None);
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection.execute_batch(
                "CREATE TRIGGER reject_human_lifecycle_resolution
                 BEFORE INSERT ON spend_lifecycle_records
                 WHEN json_extract(NEW.payload_json, '$.input.fact.kind') = 'human_resolution_confirmed'
                 BEGIN SELECT RAISE(ABORT, 'injected human lifecycle failure'); END;"
            ).unwrap();
            let failed = route(
                approval_json_request(json!({"approval_request_id": id, "decision": decision})),
                &state,
            );
            assert_eq!(failed.status, 400, "{}", failed.body);
            assert_eq!(human_approval_lifecycle_events(&state, id), pending_events);
            let current_budget = list_budgets(&state, false).unwrap().budgets.remove(0);
            assert_eq!(current_budget.frozen_amount.whole_cents(), 0);
            assert_eq!(current_budget.remaining_amount.whole_cents(), 1_000);
            {
                let governance = state.governance.lock().unwrap();
                assert!(governance.load_spend_auth_tokens().unwrap().is_empty());
                assert!(governance.load_budget_holds().unwrap().is_empty());
            }
            let still_pending = route(
                authenticated_get_request(&format!("/spend/approval?approval_request_id={id}")),
                &state,
            );
            assert_eq!(still_pending.body["status"], "pending");
            connection
                .execute_batch("DROP TRIGGER reject_human_lifecycle_resolution;")
                .unwrap();
            let retried = route(
                approval_json_request(json!({"approval_request_id": id, "decision": decision})),
                &state,
            );
            assert_eq!(retried.status, 200, "{}", retried.body);
            assert_human_approval_lifecycle(
                &state,
                id,
                Some(if decision == "approve" {
                    "approved"
                } else {
                    "declined"
                }),
            );
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn duplicate_agent_registration_reuses_records_after_restart() {
        let path = std::env::temp_dir().join(format!("hubu-api-restart-{}.sqlite", UserId::new()));
        let (_user, first_agent) = {
            let state =
                ServerState::new_with_db_path(&path).expect("server state should initialize");
            let user = init(
                json!({
                    "display_name": "Alice Example",
                    "email": "alice@example.com",
                })
                .to_string(),
                &state,
            )
            .expect("init should create an explicit user");

            let agent = register_agent(
                json!({
                    "name": "settlement-agent",
                    "version": "v1",
                })
                .to_string(),
                &state,
            )
            .expect("agent should register under initialized user");
            assert_eq!(agent.user_id, user.user_id);
            (user, agent)
        };

        let restarted =
            ServerState::new_with_db_path(&path).expect("server state should reload from storage");
        let reused = register_agent(
            json!({
                "name": "settlement-agent",
                "version": "v1",
            })
            .to_string(),
            &restarted,
        )
        .expect("matching agent registration should reuse records after restart");

        assert_eq!(reused.identity_resolution, "reused");
        assert_eq!(reused.agent_id, first_agent.agent_id);
        assert_eq!(reused.version_id, first_agent.version_id);
        assert_eq!(reused.account_id, first_agent.account_id);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn governance_and_payment_audit_state_survive_restart() {
        let path = std::env::temp_dir().join(format!(
            "hubu-api-governance-restart-{}.sqlite",
            UserId::new()
        ));
        let (user_id, account_id) = {
            let state =
                ServerState::new_with_db_path(&path).expect("server state should initialize");
            let user = init(
                json!({
                    "display_name": "Alice Example",
                    "email": "alice@example.com",
                })
                .to_string(),
                &state,
            )
            .expect("init should create an explicit user");
            let agent = register_agent(
                json!({
                    "name": "durable-agent",
                    "version": "v1",
                })
                .to_string(),
                &state,
            )
            .expect("agent should register");
            add_policy(
                json!({
                    "agent_id": agent.agent_id,
                    "daily_limit": "50.00",
                })
                .to_string(),
                &state,
            )
            .expect("policy should be added");
            create_test_agent_budget(&state, &agent.agent_id, 10_000);
            spend(
                json!({
                    "operation_key": "restart-audit-job",
                    "account_id": agent.account_id,
                    "amount": "25.00",
                    "reason": "restart audit purchase",
                    "merchant": "Acme Cafe",
                })
                .to_string(),
                &state,
            )
            .expect("spend should be approved and paid");
            (user.user_id, agent.account_id)
        };

        let restarted =
            ServerState::new_with_db_path(&path).expect("server state should reload from storage");
        let budgets = list_budgets(&restarted, false).expect("budgets should reload");
        assert_eq!(budgets.budgets.len(), 1);
        assert_eq!(budgets.budgets[0].consumed_amount.whole_cents(), 2_500);
        assert_eq!(budgets.budgets[0].remaining_amount.whole_cents(), 7_500);

        let ledger = list_ledger(&restarted, &ReadScope::Owner).expect("ledger should reload");
        assert_eq!(ledger.transactions.len(), 1);
        assert_eq!(ledger.transactions[0].owner_user_id, user_id);

        let attempts = restarted
            .payment_attempts
            .lock()
            .expect("payment attempt store lock should not be poisoned")
            .list_payment_attempts()
            .expect("payment attempts should reload");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].status, PaymentStatus::Succeeded);

        let resumed_spend = spend(
            json!({
                "operation_key": "post-restart-policy-job",
                "account_id": account_id,
                "amount": "10.00",
                "reason": "post-restart policy spend",
                "merchant": "Acme Cafe",
            })
            .to_string(),
            &restarted,
        )
        .expect("restarted server should still have the policy assignment");
        assert_eq!(resumed_spend.decision, "allow");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn scope_input_contract_marks_missing_merchant_and_typed_scope_as_omitted() {
        let inputs = spend_scope_inputs(5, Currency::Usd, false, None, None, None);
        let value = serde_json::to_value(inputs).unwrap();
        assert_eq!(
            value["amount_minor"],
            json!({"source":"supplied","value":5})
        );
        assert_eq!(
            value["currency"],
            json!({"source":"inferred","value":"usd"})
        );
        assert_eq!(value["merchant"], json!({"source":"omitted","value":null}));
        assert_eq!(
            value["billing_merchant"],
            json!({"source":"omitted","value":null})
        );
    }

    #[test]
    fn spend_currency_normalizes_usd_and_rejects_unsupported_values() {
        assert_eq!(normalize_spend_currency(None).unwrap(), Currency::Usd);
        assert_eq!(
            normalize_spend_currency(Some(" USD ")).unwrap(),
            Currency::Usd
        );
        let error = normalize_spend_currency(Some("eur")).unwrap_err();
        assert!(error.to_string().contains("unsupported currency `eur`"));
    }

    #[test]
    fn needs_approval_explains_the_unmet_automatic_allow_condition() {
        let evaluation = hubu_core::policy::Evaluation {
            policy_id: "merchant-policy".to_string(),
            policy_version: "v1".to_string(),
            decision: Effect::NeedsApproval,
            reasons: Vec::new(),
            rule_results: vec![hubu_core::policy::RuleResult {
                rule_id: "allow_approved_merchant".to_string(),
                matched: false,
                effect: None,
                reason: None,
                configured_effect: Some(Effect::Allow),
                condition: Some("merchant equals `approved.example`".to_string()),
            }],
        };

        let response = serde_json::to_value(policy_decision_response(&evaluation)).unwrap();
        assert!(response["summary"]
            .as_str()
            .unwrap()
            .contains("no automatic-allow rule matched"));
        assert_eq!(
            response["decisive_conditions"][0],
            json!({
                "rule_id":"allow_approved_merchant",
                "effect":"allow",
                "matched":false,
                "condition":"merchant equals `approved.example`"
            })
        );
    }

    #[test]
    fn authorization_machine_timestamp_remains_utc() {
        let (path, _state, _agent, authorization) =
            setup_executor_authorization("machine-utc-expiration");
        let expiration = authorization.authorization_expires_at.unwrap();
        assert!(expiration.ends_with("+00:00") || expiration.ends_with('Z'));
        std::fs::remove_file(path).ok();
    }

    fn human_approval_lifecycle_events(state: &ServerState, decision_id: &str) -> Vec<Value> {
        let owner = authenticated_user_context(state).unwrap();
        state
            .governance
            .lock()
            .unwrap()
            .lifecycle_snapshot(&owner.user_id, None)
            .unwrap()
            .events
            .into_iter()
            .filter_map(|record| {
                let event = serde_json::to_value(record.event).unwrap();
                (event["correlation"]["decision_id"] == decision_id).then(|| {
                    json!({
                        "event_id": record.event_id,
                        "sequence": record.sequence,
                        "recorded_at": record.recorded_at,
                        "agent_id": record.agent_public_id,
                        "account_id": record.account_public_id,
                        "event": event,
                    })
                })
            })
            .collect()
    }

    fn assert_human_approval_lifecycle(
        state: &ServerState,
        decision_id: &str,
        resolution: Option<&str>,
    ) -> Vec<Value> {
        let events = human_approval_lifecycle_events(state, decision_id);
        let mut kinds = events
            .iter()
            .map(|record| record["event"]["fact"]["kind"].as_str().unwrap())
            .collect::<Vec<_>>();
        kinds.sort_unstable();
        let mut expected = vec!["initial_policy", "human_escalation"];
        if resolution.is_some() {
            expected.push("human_resolution_confirmed");
        }
        if resolution == Some("approved") {
            expected.push("authorization_granted");
        }
        expected.sort_unstable();
        assert_eq!(kinds, expected);
        let owner = authenticated_user_context(state).unwrap();
        for record in &events {
            let event = &record["event"];
            assert_eq!(
                event["requested_amount"]["value"]["amount"],
                json!({"units": "6000000", "scale": 6})
            );
            match event["fact"]["kind"].as_str().unwrap() {
                "initial_policy" => {
                    assert_eq!(event["fact"]["decision"], "needs_approval");
                    assert_eq!(event["source"], "policy_engine");
                }
                "human_escalation" => {
                    assert_eq!(event["fact"]["approval_request_id"], decision_id);
                    assert_eq!(event["source"], "human_approval");
                }
                "human_resolution_confirmed" => {
                    assert_eq!(event["fact"]["approval_request_id"], decision_id);
                    assert_eq!(event["fact"]["resolution"], resolution.unwrap());
                    assert_eq!(
                        event["fact"]["confirmed_by_user_id"],
                        owner.user_id.to_string()
                    );
                    assert_eq!(event["source"], "human_approval");
                }
                "authorization_granted" => {
                    assert_eq!(event["fact"]["authorization_id"], decision_id);
                    assert_eq!(event["source"], "human_approval");
                }
                other => panic!("unexpected human approval lifecycle fact: {other}"),
            }
        }
        events
    }

    fn setup_pending_approval(
        test_name: &str,
    ) -> (
        std::path::PathBuf,
        ServerState,
        RegisterAgentHttpResponse,
        HttpResponse,
    ) {
        setup_pending_approval_with_lease_config(
            test_name,
            LeaseConfig::default(),
            "/spend/authorize",
        )
    }

    fn setup_pending_approval_with_lease_config(
        test_name: &str,
        lease_config: LeaseConfig,
        spend_path: &str,
    ) -> (
        std::path::PathBuf,
        ServerState,
        RegisterAgentHttpResponse,
        HttpResponse,
    ) {
        setup_pending_approval_with_lease_config_and_merchant(
            test_name,
            lease_config,
            spend_path,
            "Acme Cafe",
        )
    }

    fn setup_pending_approval_with_lease_config_and_merchant(
        test_name: &str,
        lease_config: LeaseConfig,
        spend_path: &str,
        merchant: &str,
    ) -> (
        std::path::PathBuf,
        ServerState,
        RegisterAgentHttpResponse,
        HttpResponse,
    ) {
        let path =
            std::env::temp_dir().join(format!("hubu-api-{test_name}-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path_and_lease_config(&path, lease_config)
            .expect("server state should initialize");
        init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");
        let agent = register_agent(
            json!({
                "name": format!("{test_name}-agent"),
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register");
        add_policy(
            json!({
                "agent_id": agent.agent_id,
                "daily_limit": "5.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should be added");
        create_test_agent_budget(&state, &agent.agent_id, 1_000);
        let pending = route(
            authenticated_json_request(
                spend_path,
                json!({
                    "operation_key": format!("{test_name}-operation"),
                    "account_id": agent.account_id,
                    "amount": "6.00",
                    "reason": "requires human approval",
                    "merchant": merchant,
                }),
            ),
            &state,
        );
        assert_eq!(pending.status, 200);
        (path, state, agent, pending)
    }

    fn setup_executor_authorization(
        test_name: &str,
    ) -> (
        std::path::PathBuf,
        ServerState,
        RegisterAgentHttpResponse,
        SpendHttpResponse,
    ) {
        setup_executor_authorization_with_lease_config(test_name, LeaseConfig::default())
    }

    fn setup_executor_authorization_with_lease_config(
        test_name: &str,
        lease_config: LeaseConfig,
    ) -> (
        std::path::PathBuf,
        ServerState,
        RegisterAgentHttpResponse,
        SpendHttpResponse,
    ) {
        setup_executor_authorization_with_identity_and_lease_config(
            test_name,
            lease_config,
            None,
            "hubu-logo-demo",
        )
    }

    fn setup_executor_authorization_with_identity(
        test_name: &str,
        task_id: Option<Value>,
        reason: &str,
    ) -> (
        std::path::PathBuf,
        ServerState,
        RegisterAgentHttpResponse,
        SpendHttpResponse,
    ) {
        setup_executor_authorization_with_identity_and_lease_config(
            test_name,
            LeaseConfig::default(),
            task_id,
            reason,
        )
    }

    fn setup_executor_authorization_with_identity_and_lease_config(
        test_name: &str,
        lease_config: LeaseConfig,
        task_id: Option<Value>,
        reason: &str,
    ) -> (
        std::path::PathBuf,
        ServerState,
        RegisterAgentHttpResponse,
        SpendHttpResponse,
    ) {
        let path =
            std::env::temp_dir().join(format!("hubu-api-{test_name}-{}.sqlite", UserId::new()));
        let state = ServerState::new_with_db_path_and_lease_config(&path, lease_config)
            .expect("server state should initialize");
        let _user = init(
            json!({
                "display_name": "Alice Example",
                "email": "alice@example.com",
            })
            .to_string(),
            &state,
        )
        .expect("init should create an explicit user");

        let agent = register_agent(
            json!({
                "name": format!("{test_name}-agent"),
                "version": "v1",
            })
            .to_string(),
            &state,
        )
        .expect("agent should register under initialized user");

        add_policy(
            json!({
                "agent_id": agent.agent_id,
                "daily_limit": "5.00",
            })
            .to_string(),
            &state,
        )
        .expect("policy should allow executor spend");

        create_test_agent_budget(&state, &agent.agent_id, 500);

        let mut request = json!({
            "operation_key": format!("{test_name}-operation"),
            "account_id": agent.account_id,
            "amount": "5.00",
            "reason": reason,
            "merchant": "gongbu.image",
        });
        if let Some(task_id) = task_id {
            request["task_id"] = task_id;
        }
        let authorization =
            authorize_spend(request.to_string(), &state).expect("spend should authorize");

        (path, state, agent, authorization)
    }

    #[test]
    fn recognizes_only_explicit_operational_probe_requests() {
        assert!(is_operational_probe(&public_request("GET", "/health")));
        assert!(is_operational_probe(&public_request(
            "GET",
            "/version?verbose=true"
        )));
        assert!(is_operational_probe(&public_request(
            "GET",
            "/spend/executor/reconciliation?operational_probe=gongbu_credential_check"
        )));
        assert!(!is_operational_probe(&public_request("GET", "/agents")));
        assert!(!is_operational_probe(&public_request(
            "GET",
            "/agents?all=true"
        )));
        assert!(!is_operational_probe(&public_request(
            "GET",
            "/spend/executor/reconciliation?all=true&operational_probe=gongbu_credential_check"
        )));
        assert!(!is_operational_probe(&public_request(
            "POST",
            "/spend/executor/reconciliation?operational_probe=gongbu_credential_check"
        )));
        assert!(!is_operational_probe(&public_request(
            "GET",
            "/health/details"
        )));
        assert!(!is_operational_probe(&public_request(
            "GET",
            "/spend/health"
        )));
    }

    fn automatic_capture_policy_yaml(cap: &str) -> String {
        format!(
            "id: reused_capture_identity\nversion: reused-label\ndefault_effect: allow\nrules:\n  - id: deny_over_cap\n    effect: deny\n    when:\n      op: gt\n      field: amount\n      value:\n        money: \"{cap}\"\n    reason: request exceeds cap\n"
        )
    }

    fn automatic_capture_policy_evidence(state: &ServerState, decision_id: &str) -> Value {
        let owner = authenticated_user_context(state).unwrap();
        state
            .governance
            .lock()
            .unwrap()
            .lifecycle_snapshot(&owner.user_id, None)
            .unwrap()
            .events
            .into_iter()
            .map(|record| serde_json::to_value(record.event).unwrap())
            .find(|event| {
                event["correlation"]["decision_id"] == decision_id
                    && event["fact"]["kind"] == "initial_policy"
            })
            .expect("the actual initial policy evaluation should be captured")["explanation"]
            ["policy"]["value"]
            .clone()
    }

    fn automatic_capture_assert_policy_ref(
        state: &ServerState,
        decision_id: &str,
        policy: &AddPolicyHttpResponse,
    ) -> Value {
        let evidence = automatic_capture_policy_evidence(state, decision_id);
        assert_eq!(evidence["policy_id"], policy.policy_id);
        assert_eq!(evidence["revision"], policy.revision);
        assert_eq!(evidence["payload_hash"], policy.payload_hash);
        evidence
    }

    #[test]
    fn automatic_capture_preserves_default_override_and_reused_label_replay_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let state = ServerState::new_with_db_path(temp.path().join("capture.sqlite")).unwrap();
        let override_agent = register_agent(
            json!({"name":"capture-override", "version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        let default_agent = register_agent(
            json!({"name":"capture-default", "version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &override_agent.agent_id, 100);
        create_test_agent_budget(&state, &default_agent.agent_id, 100);
        let default = add_policy(
            json!({"declarative_key":"capture-default", "policy_yaml":automatic_capture_policy_yaml("0.10")}).to_string(),
            &state,
        )
        .unwrap();
        let initial_override = add_policy(
            json!({"agent_id":override_agent.agent_id, "declarative_key":"capture-override", "policy_yaml":automatic_capture_policy_yaml("0.01")}).to_string(),
            &state,
        )
        .unwrap();
        assert_ne!(default.policy_id, initial_override.policy_id);
        assert_eq!(default.policy_version, initial_override.policy_version);

        let denied_body = json!({"operation_key":"capture-old-override", "account_id":override_agent.account_id, "amount": "0.05", "reason":"inspect the selected override"}).to_string();
        let denied = authorize_spend(denied_body.clone(), &state).unwrap();
        assert_eq!(denied.decision, "deny");
        let original_evidence =
            automatic_capture_assert_policy_ref(&state, &denied.decision_id, &initial_override);
        assert_eq!(
            original_evidence["amount_constraints"][0]["configured"]["amount"]["units"],
            "10000"
        );
        let allowed = authorize_spend(
            json!({"operation_key":"capture-default-allow", "account_id":default_agent.account_id, "amount": "0.05", "reason":"inspect the selected default"}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(allowed.decision, "allow");
        automatic_capture_assert_policy_ref(&state, &allowed.decision_id, &default);

        let revised_override = add_policy(
            json!({"agent_id":override_agent.agent_id, "declarative_key":"capture-override", "expected_revision":1, "policy_yaml":automatic_capture_policy_yaml("0.10")}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(revised_override.policy_id, initial_override.policy_id);
        assert_eq!(
            revised_override.policy_version,
            initial_override.policy_version
        );
        assert_eq!(revised_override.revision, 2);
        assert_ne!(revised_override.payload_hash, initial_override.payload_hash);
        let owner = authenticated_user_context(&state).unwrap();
        let before_replay = state
            .governance
            .lock()
            .unwrap()
            .lifecycle_snapshot(&owner.user_id, None)
            .unwrap();
        let replay = authorize_spend(denied_body, &state).unwrap();
        assert_eq!(replay.decision, "deny");
        assert_eq!(replay.decision_id, denied.decision_id);
        assert!(replay.idempotent_replay);
        assert_eq!(
            automatic_capture_policy_evidence(&state, &replay.decision_id),
            original_evidence
        );
        let after_replay = state
            .governance
            .lock()
            .unwrap()
            .lifecycle_snapshot(&owner.user_id, None)
            .unwrap();
        assert_eq!(before_replay.watermark, after_replay.watermark);

        let updated = authorize_spend(
            json!({"operation_key":"capture-new-override", "account_id":override_agent.account_id, "amount": "0.05", "reason":"inspect the revised override"}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(updated.decision, "allow");
        automatic_capture_assert_policy_ref(&state, &updated.decision_id, &revised_override);
    }

    #[test]
    fn automatic_capture_pins_selected_payload_before_a_same_label_revision_change() {
        let temp = tempfile::tempdir().unwrap();
        let state = ServerState::new_with_db_path(temp.path().join("capture.sqlite")).unwrap();
        let agent = register_agent(
            json!({"name":"capture-pinned-selection", "version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        create_test_agent_budget(&state, &agent.agent_id, 100);
        let original = add_policy(
            json!({"agent_id":agent.agent_id, "policy_yaml":automatic_capture_policy_yaml("0.01")})
                .to_string(),
            &state,
        )
        .unwrap();
        let owner = authenticated_user_context(&state).unwrap();
        let internal_agent = resolve_agent_id_for_user(&agent.agent_id, &owner, &state).unwrap();
        let selected = policy_for_spend(&state, &owner.user_id, &internal_agent)
            .unwrap()
            .unwrap();
        let revised = add_policy(
            json!({"agent_id":agent.agent_id, "expected_revision":1, "policy_yaml":automatic_capture_policy_yaml("0.10")}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(revised.policy_version, original.policy_version);
        assert_eq!(revised.revision, 2);
        let account = state
            .registration
            .lock()
            .unwrap()
            .account_for_pub_id(&agent.account_id)
            .unwrap()
            .unwrap();
        let outcome = {
            let mut spend = state.spend.lock().unwrap();
            let mut budgets = state.budgets.lock().unwrap();
            let mut governance = state.governance.lock().unwrap();
            SpendApprovalService
                .authorize_selected_at(
                    AuthorizeSpendRequest {
                        session_id: None,
                        operation_key: "capture-pinned-old-selection".into(),
                        user: owner,
                        agent_id: internal_agent,
                        agent_account_id: account.id,
                        amount: Amount::from_legacy_cents(5).unwrap(),
                        currency: Currency::Usd,
                        merchant: None,
                        execution_scope: None,
                        task_id: None,
                        reason: "the selection occurred before the policy edit".into(),
                        lease_profile: "default".into(),
                    },
                    &selected,
                    &mut spend,
                    &mut budgets,
                    &mut *governance,
                    Utc::now(),
                )
                .unwrap()
        };
        let SpendAuthorizationOutcome::Rejected(denied) = outcome else {
            panic!("the pinned earlier cap must still deny the request")
        };
        assert_eq!(denied.decision, Effect::Deny);
        automatic_capture_assert_policy_ref(
            &state,
            &denied.evaluation.decision_id.to_string(),
            &original,
        );
        let current = authorize_spend(
            json!({"operation_key":"capture-current-selection", "account_id":agent.account_id, "amount": "0.05", "reason":"use the current cached revision"}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(current.decision, "allow");
        automatic_capture_assert_policy_ref(&state, &current.decision_id, &revised);
    }

    #[test]
    fn automatic_capture_refreshes_shared_assignment_refs_and_rehydrates_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("capture.sqlite");
        let state = ServerState::new_with_db_path(&path).unwrap();
        let first = register_agent(
            json!({"name":"capture-shared-one", "version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        let second = register_agent(
            json!({"name":"capture-shared-two", "version":"v1"}).to_string(),
            &state,
        )
        .unwrap();
        for agent in [&first, &second] {
            create_test_agent_budget(&state, &agent.agent_id, 100);
        }
        let initial = add_policy(
            json!({"agent_id":first.agent_id, "policy_yaml":automatic_capture_policy_yaml("0.01")})
                .to_string(),
            &state,
        )
        .unwrap();
        let attached = add_policy(
            json!({"agent_id":second.agent_id, "expected_revision":1, "policy_yaml":automatic_capture_policy_yaml("0.01")}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(initial.policy_id, attached.policy_id);
        let revised = add_policy(
            json!({"agent_id":first.agent_id, "expected_revision":1, "policy_yaml":automatic_capture_policy_yaml("0.10")}).to_string(),
            &state,
        )
        .unwrap();
        assert_eq!(revised.revision, 2);
        let mut before_restart = Vec::new();
        for (index, agent) in [&first, &second].into_iter().enumerate() {
            let body = json!({"operation_key":format!("capture-shared-before-{index}"), "account_id":agent.account_id, "amount": "0.05", "reason":"verify every refreshed assignment"}).to_string();
            let response = authorize_spend(body.clone(), &state).unwrap();
            assert_eq!(response.decision, "allow");
            automatic_capture_assert_policy_ref(&state, &response.decision_id, &revised);
            before_restart.push((body, response.decision_id));
        }
        drop(state);
        let reopened = ServerState::new_with_db_path(&path).unwrap();
        let owner = authenticated_user_context(&reopened).unwrap();
        let watermark = reopened
            .governance
            .lock()
            .unwrap()
            .lifecycle_snapshot(&owner.user_id, None)
            .unwrap()
            .watermark;
        for (body, decision_id) in before_restart {
            let replay = authorize_spend(body, &reopened).unwrap();
            assert!(replay.idempotent_replay);
            assert_eq!(replay.decision_id, decision_id);
            automatic_capture_assert_policy_ref(&reopened, &decision_id, &revised);
        }
        assert_eq!(
            reopened
                .governance
                .lock()
                .unwrap()
                .lifecycle_snapshot(&owner.user_id, None)
                .unwrap()
                .watermark,
            watermark
        );
        for (index, agent) in [&first, &second].into_iter().enumerate() {
            let response = authorize_spend(
                json!({"operation_key":format!("capture-shared-after-{index}"), "account_id":agent.account_id, "amount": "0.05", "reason":"verify the rehydrated policy snapshot"}).to_string(),
                &reopened,
            )
            .unwrap();
            assert_eq!(response.decision, "allow");
            automatic_capture_assert_policy_ref(&reopened, &response.decision_id, &revised);
        }
    }
}
