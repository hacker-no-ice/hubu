//! Per-agent credential at startup (v0.3.1 spec, section 5.2).
//!
//! `hubu init <harness> --agent <role>` starts this server with
//! `--credential-file <path>` and a registration credential. On first start
//! the server mints the agent secret, keeps it in the agent's credential file
//! (mode 0600) and registers with Hubu sending only the verification hash. The
//! agent stays pending until the owner confirms it; Hubu refuses its spend with
//! `agent_pending_owner_confirmation` until then.
//!
//! The secret is first written to `<file>.pending` and moved into place only
//! after Hubu has recorded its hash, so a registration that never arrived is
//! retried with the same secret on the next start instead of leaving a file
//! Hubu does not know. Re-registering the same identity with the same hash is
//! idempotent on the server.
//!
//! With a credential file the server never reads the ambient
//! `HUBU_UNIFIED_HUBU_BEARER_TOKEN` or `_FILE`: if the agent credential cannot
//! be used, the Hubu backend stays unconfigured rather than falling back.
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use hubu_common::{
    agent_credential::{format_credential, parse_credential, CredentialKind},
    registration::{
        fingerprint_payload, identity_payload, valid_registration_slug,
        REGISTRATION_PROTOCOL_VERSION,
    },
};
use reqwest::{blocking::Client, header, StatusCode, Url};
use serde_json::{json, Value};
use thiserror::Error;

pub const CREDENTIAL_FILE_FLAG: &str = "--credential-file";

pub(crate) const REGISTRATION_TOKEN_FILE_ENV: &str = "HUBU_REGISTRATION_TOKEN_FILE";
pub(crate) const REGISTRATION_OWNER_ID_ENV: &str = "HUBU_REGISTRATION_OWNER_ID";
pub(crate) const REGISTRATION_HARNESS_ENV: &str = "HUBU_REGISTRATION_HARNESS";
pub(crate) const REGISTRATION_ROLE_ENV: &str = "HUBU_REGISTRATION_ROLE";
pub(crate) const REGISTRATION_MODEL_PROVIDER_ENV: &str = "HUBU_REGISTRATION_MODEL_PROVIDER";
pub(crate) const REGISTRATION_MODEL_ENV: &str = "HUBU_REGISTRATION_MODEL";

const LEGACY_HARNESS: &str = "codex";
const REGISTER_PATH: &str = "agents/register";
const REGISTER_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum AgentCredentialError {
    #[error("the agent credential file could not be read")]
    ReadCredentialFile,
    #[error(
        "the agent credential file does not hold a Hubu agent credential; the owner can replace it with `hubu agent rotate`"
    )]
    InvalidCredentialFile,
    #[error("the agent credential file could not be written ({0})")]
    WriteCredentialFile(io::ErrorKind),
    #[error("{0} is required to register this agent; run `hubu init <harness>` again")]
    MissingSetting(&'static str),
    #[error("{0} must be 1 to 64 lowercase letters, digits, `-` or `_`, beginning with a letter")]
    InvalidSlug(&'static str),
    #[error(
        "the registration credential file could not be read or is not a Hubu registration credential; run `hubu init <harness>` again"
    )]
    RegistrationCredential,
    #[error("HUBU_UNIFIED_HUBU_ENDPOINT is required to register this agent")]
    MissingEndpoint,
    #[error("Hubu could not be reached to register this agent; the next start retries")]
    Unreachable,
    #[error("Hubu refused the registration ({code}): {message}")]
    Refused { code: String, message: String },
}

/// What startup knows about the agent credential it will present.
#[derive(Debug)]
pub struct AgentCredential {
    token: String,
    /// `credential_status` from a registration made by this start; `None`
    /// when the credential file already existed.
    pub registered_status: Option<String>,
    pub agent_id: Option<String>,
}

impl AgentCredential {
    pub fn into_token(self) -> String {
        self.token
    }

    /// One line for the harness's MCP log. Never includes the credential.
    pub fn startup_notice(&self) -> Option<String> {
        let status = self.registered_status.as_deref()?;
        let agent = self.agent_id.as_deref().unwrap_or("this agent");
        Some(match status {
            "pending" => format!(
                "registered {agent}; it waits for the owner to confirm it on the Hubu portal or with `hubu agent confirm`"
            ),
            other => format!("registered {agent}; credential status {other}"),
        })
    }
}

/// Settings `hubu init` passes for a first-start registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegistrationSettings {
    token_file: PathBuf,
    owner_id: String,
    harness: String,
    role: Option<String>,
    model: Option<(String, String)>,
}

impl RegistrationSettings {
    pub(crate) fn from_lookup(
        mut lookup: impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, AgentCredentialError> {
        let mut value = |name| lookup(name).filter(|value: &String| !value.trim().is_empty());
        let token_file = value(REGISTRATION_TOKEN_FILE_ENV)
            .map(PathBuf::from)
            .ok_or(AgentCredentialError::MissingSetting(
                REGISTRATION_TOKEN_FILE_ENV,
            ))?;
        let owner_id = value(REGISTRATION_OWNER_ID_ENV).ok_or(
            AgentCredentialError::MissingSetting(REGISTRATION_OWNER_ID_ENV),
        )?;
        let harness = value(REGISTRATION_HARNESS_ENV).unwrap_or_else(|| LEGACY_HARNESS.into());
        let role = value(REGISTRATION_ROLE_ENV);
        let provider = value(REGISTRATION_MODEL_PROVIDER_ENV);
        let model = value(REGISTRATION_MODEL_ENV);
        if !valid_registration_slug(&harness) {
            return Err(AgentCredentialError::InvalidSlug(REGISTRATION_HARNESS_ENV));
        }
        if role.as_deref().is_some_and(|r| !valid_registration_slug(r)) {
            return Err(AgentCredentialError::InvalidSlug(REGISTRATION_ROLE_ENV));
        }
        if harness != LEGACY_HARNESS && role.is_none() {
            return Err(AgentCredentialError::MissingSetting(REGISTRATION_ROLE_ENV));
        }
        Ok(Self {
            token_file,
            owner_id,
            harness,
            role,
            model: provider.zip(model),
        })
    }

    /// The registration body without `agent_credential`. A named role gets the
    /// harness-agent identity; role-less Codex keeps the v0.3.0 payload and
    /// default name, as the owner CLI does.
    pub(crate) fn envelope(&self, legacy_name: impl FnOnce() -> String) -> Value {
        let name = self.role.clone().unwrap_or_else(legacy_name);
        let role_harness = self.role.as_ref().map(|_| self.harness.as_str());
        let identity = identity_payload(
            REGISTRATION_PROTOCOL_VERSION,
            &self.owner_id,
            &name,
            role_harness,
        );
        let display_name = identity["agent_name"].clone();
        let identity_fingerprint = fingerprint_payload(&identity);
        let mut version = json!({
            "protocol_version": REGISTRATION_PROTOCOL_VERSION,
            "identity_fingerprint": identity_fingerprint,
            "version_label": env!("CARGO_PKG_VERSION"),
            "runtime": {"provider": self.harness, "environment": "development"},
            "hubu_client": {"name": "hubu-unified-mcp", "version": env!("CARGO_PKG_VERSION")},
        });
        if let Some((provider, model)) = &self.model {
            version["model"] = json!({"provider": provider, "model": model});
        }
        let version_fingerprint = fingerprint_payload(&version);
        json!({
            "protocol_version": REGISTRATION_PROTOCOL_VERSION,
            "identity": {"payload": identity, "fingerprint": identity_fingerprint},
            "version": {"payload": version, "fingerprint": version_fingerprint},
            "review": {
                "display_name": display_name,
                "description": "Registered by the Hubu MCP server on first start",
            },
        })
    }
}

/// Returns the agent credential to present, registering it first when this
/// is the agent's first start.
pub fn load_or_register(
    credential_file: &Path,
    endpoint: Option<&str>,
    lookup: impl FnMut(&str) -> Option<String>,
) -> Result<AgentCredential, AgentCredentialError> {
    if let Some(token) = read_agent_credential(credential_file)? {
        return Ok(AgentCredential {
            token,
            registered_status: None,
            agent_id: None,
        });
    }
    let settings = RegistrationSettings::from_lookup(lookup)?;
    let endpoint = endpoint
        .filter(|value| !value.trim().is_empty())
        .ok_or(AgentCredentialError::MissingEndpoint)?;
    let registration_token = read_registration_credential(&settings.token_file)?;
    // One first start at a time per credential file: a start that waited for
    // another uses the credential that one finished instead of registering.
    let _first_start = first_start_lock(credential_file)?;
    if let Some(token) = read_agent_credential(credential_file)? {
        return Ok(AgentCredential {
            token,
            registered_status: None,
            agent_id: None,
        });
    }
    let pending_file = pending_path(credential_file);
    let token = pending_or_minted(&pending_file)?;
    let response = register(endpoint, &registration_token, &settings, &token)?;
    let token = promote(&pending_file, credential_file, token)?;
    Ok(AgentCredential {
        token,
        registered_status: response["credential_status"].as_str().map(str::to_owned),
        agent_id: response["agent_id"].as_str().map(str::to_owned),
    })
}

fn pending_path(credential_file: &Path) -> PathBuf {
    sibling(credential_file, ".pending")
}

fn sibling(credential_file: &Path, suffix: &str) -> PathBuf {
    let mut name = credential_file
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(suffix);
    credential_file.with_file_name(name)
}

/// Holds an exclusive lock on `<credential file>.lock` until dropped.
fn first_start_lock(credential_file: &Path) -> Result<fs::File, AgentCredentialError> {
    let failed = |error: io::Error| AgentCredentialError::WriteCredentialFile(error.kind());
    create_private_parent(credential_file).map_err(failed)?;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let lock = options
        .open(sibling(credential_file, ".lock"))
        .map_err(failed)?;
    lock.lock().map_err(failed)?;
    Ok(lock)
}

fn create_private_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(parent)?;
    }
    Ok(())
}

/// `Ok(None)` when the file does not exist. Anything else that is not an
/// agent credential fails closed and is never overwritten.
fn read_agent_credential(path: &Path) -> Result<Option<String>, AgentCredentialError> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(AgentCredentialError::ReadCredentialFile),
    };
    let token = contents.trim();
    match parse_credential(token) {
        Some(parsed) if parsed.kind == CredentialKind::Agent => Ok(Some(token.to_owned())),
        _ => Err(AgentCredentialError::InvalidCredentialFile),
    }
}

fn read_registration_credential(path: &Path) -> Result<String, AgentCredentialError> {
    let contents =
        fs::read_to_string(path).map_err(|_| AgentCredentialError::RegistrationCredential)?;
    let token = contents.trim();
    match parse_credential(token) {
        Some(parsed) if parsed.kind == CredentialKind::Registration => Ok(token.to_owned()),
        _ => Err(AgentCredentialError::RegistrationCredential),
    }
}

/// Reuses the secret of a registration that may not have arrived, otherwise
/// mints one. `create_new` makes a concurrent start reuse the winner's secret.
fn pending_or_minted(pending: &Path) -> Result<String, AgentCredentialError> {
    loop {
        if let Some(token) = read_agent_credential(pending)? {
            return Ok(token);
        }
        let mut entropy = [0_u8; 48];
        getrandom::fill(&mut entropy)
            .map_err(|_| AgentCredentialError::WriteCredentialFile(io::ErrorKind::Other))?;
        let token = format_credential(CredentialKind::Agent, &entropy);
        match write_new_private(pending, &token) {
            Ok(()) => return Ok(token),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(AgentCredentialError::WriteCredentialFile(error.kind())),
        }
    }
}

/// Creates `path` holding `token`, never replacing an existing file. The
/// secret is written and synced to a private staging file first and then
/// hard-linked into place, so a concurrent start never reads a partial file
/// and a start killed mid-write leaves no `path` behind.
fn write_new_private(path: &Path, token: &str) -> io::Result<()> {
    create_private_parent(path)?;
    let mut suffix = [0_u8; 8];
    getrandom::fill(&mut suffix).map_err(|_| io::Error::from(io::ErrorKind::Other))?;
    let suffix: String = suffix.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut staging = path.as_os_str().to_owned();
    staging.push(format!(".{suffix}.tmp"));
    let staging = PathBuf::from(staging);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&staging)?;
    let published = file
        .write_all(format!("{token}\n").as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::hard_link(&staging, path));
    let _ = fs::remove_file(&staging);
    published
}

/// Moves the registered secret into the credential file without replacing a
/// file another start finished first; that file then wins. A concurrent start
/// that registered the same pending secret may have promoted it and removed
/// the pending file already, so a missing pending file with a completed
/// credential file is success too.
fn promote(
    pending: &Path,
    credential_file: &Path,
    token: String,
) -> Result<String, AgentCredentialError> {
    match fs::hard_link(pending, credential_file) {
        Ok(()) => {
            let _ = fs::remove_file(pending);
            Ok(token)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
            ) =>
        {
            match read_agent_credential(credential_file)? {
                Some(existing) => {
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        let _ = fs::remove_file(pending);
                    }
                    Ok(existing)
                }
                None => Err(AgentCredentialError::WriteCredentialFile(error.kind())),
            }
        }
        Err(error) => Err(AgentCredentialError::WriteCredentialFile(error.kind())),
    }
}

fn register(
    endpoint: &str,
    registration_token: &str,
    settings: &RegistrationSettings,
    agent_token: &str,
) -> Result<Value, AgentCredentialError> {
    let parsed =
        parse_credential(agent_token).ok_or(AgentCredentialError::InvalidCredentialFile)?;
    let mut body = settings.envelope(legacy_agent_name);
    body["agent_credential"] = json!({
        "credential_id": parsed.credential_id,
        "verification_hash": parsed.verification_hash(),
        "harness": settings.harness,
    });
    let mut base = Url::parse(endpoint).map_err(|_| AgentCredentialError::MissingEndpoint)?;
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    let url = base
        .join(REGISTER_PATH)
        .map_err(|_| AgentCredentialError::MissingEndpoint)?;
    let client = Client::builder()
        .connect_timeout(REGISTER_CONNECT_TIMEOUT)
        .timeout(REGISTER_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| AgentCredentialError::Unreachable)?;
    let response = client
        .post(url)
        .header(
            header::AUTHORIZATION,
            format!("Bearer {registration_token}"),
        )
        .json(&body)
        .send()
        .map_err(|_| AgentCredentialError::Unreachable)?;
    let status = response.status();
    let payload: Value = response.json().unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(payload);
    }
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(AgentCredentialError::Unreachable);
    }
    Err(refusal(status, &payload))
}

fn refusal(status: StatusCode, payload: &Value) -> AgentCredentialError {
    let code = payload["error_code"]
        .as_str()
        .or_else(|| payload["error"]["code"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("http_{}", status.as_u16()));
    let message = payload["error"]
        .as_str()
        .or_else(|| payload["error"]["message"].as_str())
        .or_else(|| payload["message"].as_str())
        .unwrap_or("no message")
        .chars()
        .take(400)
        .collect();
    AgentCredentialError::Refused { code, message }
}

/// The role-less v0.3.0 Codex default, `codex-<workspace>`, matching
/// `hubu agent register`.
fn legacy_agent_name() -> String {
    let workspace = std::env::current_dir()
        .ok()
        .and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "agent".into());
    format!("codex-{workspace}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    fn registration_token() -> String {
        format_credential(CredentialKind::Registration, &[7_u8; 48])
    }

    fn agent_token(seed: u8) -> String {
        format_credential(CredentialKind::Agent, &[seed; 48])
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::write(
                dir.path().join("registration.token"),
                registration_token() + "\n",
            )
            .unwrap();
            Self { dir }
        }

        fn credential_file(&self) -> PathBuf {
            self.dir
                .path()
                .join("claude")
                .join("design")
                .join("agent.token")
        }

        fn lookup(&self, role: Option<&'static str>) -> impl FnMut(&str) -> Option<String> + '_ {
            move |name| match name {
                REGISTRATION_TOKEN_FILE_ENV => Some(
                    self.dir
                        .path()
                        .join("registration.token")
                        .display()
                        .to_string(),
                ),
                REGISTRATION_OWNER_ID_ENV => Some("usr_owner".into()),
                REGISTRATION_HARNESS_ENV => Some("claude".into()),
                REGISTRATION_ROLE_ENV => role.map(str::to_owned),
                _ => None,
            }
        }
    }

    /// One-request HTTP server answering with `status` and `body`; sends the
    /// request it saw (authorization header and JSON body) on the channel.
    fn serve_once(status: u16, body: Value) -> (String, mpsc::Receiver<(String, Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut authorization = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "authorization" => authorization = value.trim().to_owned(),
                    "content-length" => length = value.trim().parse().unwrap(),
                    _ => {}
                }
            }
            let mut raw = vec![0_u8; length];
            reader.read_exact(&mut raw).unwrap();
            assert!(
                request_line.starts_with("POST /agents/register "),
                "{request_line}"
            );
            sender
                .send((authorization, serde_json::from_slice(&raw).unwrap()))
                .unwrap();
            let body = body.to_string();
            let mut stream = stream;
            write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        (format!("http://{address}"), receiver)
    }

    #[test]
    fn first_start_mints_registers_with_only_the_hash_and_keeps_the_file_private() {
        let fixture = Fixture::new();
        let (endpoint, seen) = serve_once(
            200,
            json!({"agent_id": "agt_design", "credential_status": "pending"}),
        );
        let credential = load_or_register(
            &fixture.credential_file(),
            Some(&endpoint),
            fixture.lookup(Some("design")),
        )
        .unwrap();
        let (authorization, body) = seen.recv().unwrap();

        assert_eq!(authorization, format!("Bearer {}", registration_token()));
        assert_eq!(credential.registered_status.as_deref(), Some("pending"));
        assert!(credential
            .startup_notice()
            .unwrap()
            .contains("hubu agent confirm"));
        let token = credential.into_token();
        let parsed = parse_credential(&token).unwrap();
        assert_eq!(parsed.kind, CredentialKind::Agent);
        assert_eq!(
            body["agent_credential"],
            json!({
                "credential_id": parsed.credential_id,
                "verification_hash": parsed.verification_hash(),
                "harness": "claude",
            })
        );
        assert!(!body.to_string().contains(&token));
        let identity = &body["identity"]["payload"];
        assert_eq!(identity["agent_name"], "claude/design");
        assert_eq!(identity["role"], "design");
        assert_eq!(identity["agent_kind"], "harness_agent");
        assert_eq!(identity["owner"]["pub_id"], "usr_owner");
        assert_eq!(
            body["identity"]["fingerprint"],
            fingerprint_payload(identity)
        );
        assert_eq!(
            body["version"]["payload"]["identity_fingerprint"],
            body["identity"]["fingerprint"]
        );
        assert_eq!(
            body["version"]["fingerprint"],
            fingerprint_payload(&body["version"]["payload"])
        );

        let file = fixture.credential_file();
        assert_eq!(fs::read_to_string(&file).unwrap().trim(), token);
        assert!(!pending_path(&file).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let parent = file.parent().unwrap();
            assert_eq!(
                fs::metadata(parent).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn an_existing_credential_is_used_without_registering() {
        let fixture = Fixture::new();
        let file = fixture.credential_file();
        write_new_private(&file, &agent_token(3)).unwrap();
        // No endpoint: a registration attempt would fail.
        let credential = load_or_register(&file, None, fixture.lookup(Some("design"))).unwrap();
        assert!(credential.registered_status.is_none());
        assert!(credential.startup_notice().is_none());
        assert_eq!(credential.into_token(), agent_token(3));
    }

    #[test]
    fn a_file_that_is_not_an_agent_credential_fails_closed_and_is_kept() {
        let fixture = Fixture::new();
        let file = fixture.credential_file();
        write_new_private(&file, "hubu_shared_v030_token").unwrap();
        let error = load_or_register(
            &file,
            Some("http://127.0.0.1:1"),
            fixture.lookup(Some("design")),
        )
        .unwrap_err();
        assert!(matches!(error, AgentCredentialError::InvalidCredentialFile));
        assert!(!error.to_string().contains("hubu_shared_v030_token"));
        assert_eq!(
            fs::read_to_string(&file).unwrap().trim(),
            "hubu_shared_v030_token"
        );

        fs::remove_file(&file).unwrap();
        write_new_private(&file, &registration_token()).unwrap();
        assert!(matches!(
            load_or_register(&file, None, fixture.lookup(Some("design"))).unwrap_err(),
            AgentCredentialError::InvalidCredentialFile
        ));
    }

    #[test]
    fn an_unreachable_hubu_keeps_the_pending_secret_for_the_next_start() {
        let fixture = Fixture::new();
        let file = fixture.credential_file();
        // Bind and drop to get a port nothing listens on.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let error = load_or_register(
            &file,
            Some(&format!("http://127.0.0.1:{port}")),
            fixture.lookup(Some("design")),
        )
        .unwrap_err();
        assert!(matches!(error, AgentCredentialError::Unreachable));
        assert!(!file.exists());
        let pending = fs::read_to_string(pending_path(&file)).unwrap();

        let (endpoint, seen) = serve_once(200, json!({"credential_status": "pending"}));
        let token = load_or_register(&file, Some(&endpoint), fixture.lookup(Some("design")))
            .unwrap()
            .into_token();
        let (_, body) = seen.recv().unwrap();
        assert_eq!(token, pending.trim());
        assert_eq!(
            body["agent_credential"]["credential_id"],
            parse_credential(&token).unwrap().credential_id
        );
        assert!(file.exists());
        assert!(!pending_path(&file).exists());
    }

    #[test]
    fn a_refusal_reports_the_code_and_message_and_writes_no_credential_file() {
        let fixture = Fixture::new();
        let file = fixture.credential_file();
        let (endpoint, _seen) = serve_once(
            409,
            json!({
                "error": "this agent already has a live credential; the owner can rotate it",
                "error_code": "agent_already_registered",
            }),
        );
        let error =
            load_or_register(&file, Some(&endpoint), fixture.lookup(Some("design"))).unwrap_err();
        match error {
            AgentCredentialError::Refused { code, message } => {
                assert_eq!(code, "agent_already_registered");
                assert!(message.contains("rotate"));
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(!file.exists());
    }

    #[test]
    fn the_pending_file_appears_complete_and_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let pending = dir.path().join("role/agent.token.pending");
        let first = pending_or_minted(&pending).unwrap();
        assert_eq!(fs::read_to_string(&pending).unwrap(), format!("{first}\n"));
        // A second start reuses it, and a direct write cannot replace it.
        assert_eq!(pending_or_minted(&pending).unwrap(), first);
        let refused = write_new_private(&pending, "other").unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&pending).unwrap(), format!("{first}\n"));
        // No staging file is left beside it.
        let names: Vec<_> = fs::read_dir(pending.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("agent.token.pending")]);
    }

    #[test]
    fn a_start_that_waited_for_another_uses_its_credential_without_registering() {
        let fixture = Fixture::new();
        let file = fixture.credential_file();
        let held = first_start_lock(&file).unwrap();
        let token = agent_token(7);
        let credential = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                // Nothing listens here, so a registration attempt would fail.
                load_or_register(
                    &file,
                    Some("http://127.0.0.1:9"),
                    fixture.lookup(Some("design")),
                )
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            write_new_private(&file, &token).unwrap();
            drop(held);
            waiting.join().unwrap().unwrap()
        });
        assert_eq!(credential.registered_status, None);
        assert_eq!(credential.into_token(), token);
    }

    #[test]
    fn a_concurrent_start_that_already_promoted_the_secret_is_reused() {
        let fixture = Fixture::new();
        let file = fixture.credential_file();
        let pending = pending_path(&file);
        let token = agent_token(9);
        write_new_private(&pending, &token).unwrap();
        // The other start registered the same pending secret, linked it into
        // place and removed the pending file before this start promotes.
        fs::hard_link(&pending, &file).unwrap();
        fs::remove_file(&pending).unwrap();
        assert_eq!(promote(&pending, &file, token.clone()).unwrap(), token);

        // The other start finished first with the pending file still there.
        write_new_private(&pending, &token).unwrap();
        assert_eq!(promote(&pending, &file, token.clone()).unwrap(), token);
        assert!(!pending.exists());

        // Neither file: a real failure.
        fs::remove_file(&file).unwrap();
        assert!(matches!(
            promote(&pending, &file, token),
            Err(AgentCredentialError::WriteCredentialFile(
                io::ErrorKind::NotFound
            ))
        ));
    }

    #[test]
    fn settings_require_a_role_outside_legacy_codex_and_valid_slugs() {
        let base = |overrides: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                overrides
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
                    .or_else(|| match name {
                        REGISTRATION_TOKEN_FILE_ENV => Some("/x/registration.token".into()),
                        REGISTRATION_OWNER_ID_ENV => Some("usr_owner".into()),
                        _ => None,
                    })
            }
        };
        let legacy = RegistrationSettings::from_lookup(base(&[])).unwrap();
        assert_eq!(legacy.harness, "codex");
        assert_eq!(legacy.role, None);
        let envelope = legacy.envelope(|| "codex-hubu".into());
        assert_eq!(envelope["identity"]["payload"]["agent_kind"], "codex_agent");
        assert_eq!(envelope["identity"]["payload"]["agent_name"], "codex-hubu");

        let codex_role =
            RegistrationSettings::from_lookup(base(&[(REGISTRATION_ROLE_ENV, "review")])).unwrap();
        let envelope = codex_role.envelope(|| unreachable!());
        assert_eq!(
            envelope["identity"]["payload"]["agent_name"],
            "codex/review"
        );
        assert_eq!(envelope["identity"]["payload"]["harness"], "codex");

        assert!(matches!(
            RegistrationSettings::from_lookup(base(&[(REGISTRATION_HARNESS_ENV, "claude")])),
            Err(AgentCredentialError::MissingSetting(REGISTRATION_ROLE_ENV))
        ));
        assert!(matches!(
            RegistrationSettings::from_lookup(base(&[(REGISTRATION_ROLE_ENV, "Design")])),
            Err(AgentCredentialError::InvalidSlug(REGISTRATION_ROLE_ENV))
        ));
        assert!(matches!(
            RegistrationSettings::from_lookup(
                |name| (name == REGISTRATION_TOKEN_FILE_ENV).then(|| "/x".to_owned())
            ),
            Err(AgentCredentialError::MissingSetting(
                REGISTRATION_OWNER_ID_ENV
            ))
        ));
    }
}
