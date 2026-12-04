use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread::JoinHandle,
};
use tempfile::TempDir;

const STALE_TOKEN_FILE: &str = "/path/that/must/not/be/read/hubu-token";

fn initialized_profile(path: &Path) {
    fs::create_dir_all(path).unwrap();
    for name in ["stack.toml", "credentials.toml", "providers.toml"] {
        fs::write(path.join(name), "schema_version = 1\n").unwrap();
    }
}

fn write_active_handoff(profile: &Path, endpoint: &str, credentials: &Path) {
    initialized_profile(profile);
    fs::create_dir_all(credentials).unwrap();
    let auth = credentials.join("auth.token");
    let approval = credentials.join("approval.token");
    let reconciliation = credentials.join("reconciliation.token");
    fs::write(&auth, "profile-auth\n").unwrap();

    let generation_id = "a".repeat(64);
    let generation = profile.join("generated/generations").join(&generation_id);
    fs::create_dir_all(&generation).unwrap();
    let handoff = serde_json::to_vec_pretty(&json!({
        "schema_version": 2,
        "mcp_server": profile.join("bin/hubu-unified-mcp"),
        "hubu_endpoint": endpoint,
        "hubu_token_file": auth,
        "agent_token_file": credentials.join("retired-agent"),
        "approval_token_file": approval,
        "reconciliation_token_file": reconciliation,
        "operation_state_path": profile.join("state/operations.json"),
        "gongbu_endpoint": "http://127.0.0.1:8789",
        "gongbu_token_file": credentials.join("gongbu.token"),
    }))
    .unwrap();
    fs::write(generation.join("client-handoff.json"), &handoff).unwrap();
    let digest = format!("sha256:{:x}", Sha256::digest(&handoff));
    let manifest = json!({
        "schema_version": 1,
        "generation_id": generation_id,
        "generation": format!("generations/{generation_id}"),
        "source_schema_versions": {},
        "source_digests": {},
        "generated_file_digests": {"client-handoff.json": digest},
        "binary_provenance": [],
        "process_log_files": {},
        "restart_impact": [],
    });
    fs::write(
        profile.join("generated/active-manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

fn select_profile(hubu_home: &Path, profile: &Path) {
    let output = clean_command(hubu_home)
        .args(["stack", "select", "--profile"])
        .arg(profile)
        .output()
        .unwrap();
    assert_success(&output);
}

fn clean_command(hubu_home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hubu"));
    command
        .env("HUBU_HOME", hubu_home)
        .env_remove("HUBU_URL")
        .env_remove("HUBU_AUTH_TOKEN")
        .env_remove("HUBU_AUTH_TOKEN_FILE")
        .env_remove("HUBU_AGENT_CREDENTIAL_FILE")
        .env_remove("HUBU_AGENT_TOKEN")
        .env_remove("HUBU_AGENT_TOKEN_FILE")
        .env_remove("HUBU_APPROVAL_TOKEN")
        .env_remove("HUBU_APPROVAL_TOKEN_FILE")
        .env_remove("HUBU_RECONCILIATION_TOKEN")
        .env_remove("HUBU_RECONCILIATION_TOKEN_FILE");
    command
}

fn stale_environment(command: &mut Command) -> &mut Command {
    command
        .env("HUBU_URL", "http://127.0.0.1:1")
        .env("HUBU_AUTH_TOKEN", "stale-auth")
        .env("HUBU_AUTH_TOKEN_FILE", STALE_TOKEN_FILE)
        .env("HUBU_AGENT_TOKEN", "stale-agent")
        .env("HUBU_AGENT_TOKEN_FILE", STALE_TOKEN_FILE)
        .env("HUBU_APPROVAL_TOKEN", "stale-approval")
        .env("HUBU_APPROVAL_TOKEN_FILE", STALE_TOKEN_FILE)
        .env("HUBU_RECONCILIATION_TOKEN", "stale-reconciliation")
        .env("HUBU_RECONCILIATION_TOKEN_FILE", STALE_TOKEN_FILE)
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Server {
    endpoint: String,
    requests: JoinHandle<Vec<String>>,
}

impl Server {
    fn start(expected_requests: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = std::thread::spawn(move || {
            (0..expected_requests)
                .map(|_| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = String::new();
                    stream.read_to_string(&mut request).unwrap();
                    let first_line = request.lines().next().unwrap_or_default();
                    let (status, body) = match first_line {
                        "POST /agents/sessions HTTP/1.1" => ("200 OK", r#"{"session_id":"ags_fixture"}"#),
                        "POST /agents/sessions/end HTTP/1.1" => ("200 OK", r#"{"ended":true}"#),
                        "GET /health HTTP/1.1" => ("200 OK", r#"{"status":"ok"}"#),
                        "GET /registration/guidance HTTP/1.1" => ("200 OK", r#"{"protocol_version":"hubu-agent-registration-v1","client_filled":{}}"#),
                        "GET /registration/owner HTTP/1.1" => ("200 OK", r#"{"user_id":"usr_ccsj6w701gv7","display_name":"Fixture Owner"}"#),
                        _ => ("400 Bad Request", r#"{"error":"captured"}"#),
                    };
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    request
                })
                .collect()
        });
        Self {
            endpoint: format!("http://{address}"),
            requests,
        }
    }

    fn finish(self) -> Vec<String> {
        self.requests.join().unwrap()
    }
}

fn fixture_profile(root: &TempDir, endpoint: &str) -> (PathBuf, PathBuf) {
    let profile = root.path().join("external-profile");
    let credentials = root.path().join("credentials");
    write_active_handoff(&profile, endpoint, &credentials);
    (profile, credentials)
}

#[test]
fn registration_context_reproduces_the_released_codex_envelope() {
    let root = tempfile::tempdir().unwrap();
    let credential = root.path().join("registration.token");
    fs::write(&credential, "fixture-registration").unwrap();
    let server = Server::start(2);
    let result = Command::new(env!("CARGO_BIN_EXE_hubu"))
        .env_clear()
        .env("HUBU_HOME", root.path())
        .env("HUBU_REGISTRATION_TOKEN_FILE", credential)
        .env("HUBU_AUTH_TOKEN", "fixture-owner")
        .args([
            "--url",
            &server.endpoint,
            "register",
            "agent",
            "--name",
            "legacy-design",
            "--version",
            "v1",
            "--client-version",
            "0.3.0",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert_success(&result);
    let requests = server.finish();
    assert!(requests[1].starts_with("GET /registration/owner "));
    assert!(requests[1].contains("Authorization: Bearer fixture-registration\r\n"));
    let envelope: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let recorded: serde_json::Value = serde_json::from_str(include_str!(
        "../../hubu-api/src/tests/fixtures/v030-codex-registration.json"
    ))
    .unwrap();
    assert_eq!(envelope, recorded);
}

#[test]
fn selected_profile_replaces_stale_endpoint_and_all_credential_environment() {
    let root = tempfile::tempdir().unwrap();
    let hubu_home = root.path().join("hubu-home");
    let server = Server::start(3);
    let (profile, _) = fixture_profile(&root, &server.endpoint);
    select_profile(&hubu_home, &profile);

    let health = stale_environment(clean_command(&hubu_home).args(["health"]))
        .output()
        .unwrap();
    assert_success(&health);

    let approval = stale_environment(clean_command(&hubu_home).args([
        "spend",
        "approval",
        "approve",
        "--approval-request-id",
        "approval-1",
    ]))
    .output()
    .unwrap();
    assert!(!approval.status.success());
    let stderr = String::from_utf8_lossy(&approval.stderr);
    assert!(stderr.contains("captured"));
    assert!(stderr.contains("Waiting for the owner to confirm on this Mac…"));
    assert!(stderr.contains("HUBU_APPROVAL_TOKEN is deprecated and ignored"));
    assert!(stderr.contains("HUBU_RECONCILIATION_TOKEN_FILE is deprecated and ignored"));

    let reconciliation = stale_environment(clean_command(&hubu_home).args([
        "spend",
        "reconcile",
        "not-billed",
        "--claim-id",
        "claim-1",
        "--provider-reference",
        "provider-1",
        "--evidence",
        "not-billed",
    ]))
    .output()
    .unwrap();
    assert!(!reconciliation.status.success());
    assert!(String::from_utf8_lossy(&reconciliation.stderr).contains("captured"));

    let requests = server.finish();
    assert!(!requests[0].contains("Authorization:"));
    assert!(requests[1].contains("Authorization: Bearer profile-auth\r\n"));
    assert!(requests[1].contains("X-Hubu-Client: cli\r\n"));
    assert!(!requests[1].contains("X-Hubu-Approval-Capability:"));
    assert!(requests[2].contains("Authorization: Bearer profile-auth\r\n"));
    assert!(!requests[2].contains("X-Hubu-Reconciliation-Capability:"));
    assert!(requests.iter().all(|request| !request.contains("stale-")));
}

#[test]
fn explicit_url_uses_legacy_environment_even_with_a_selected_profile() {
    let root = tempfile::tempdir().unwrap();
    let hubu_home = root.path().join("hubu-home");
    let unused_server = Server::start(0);
    let (profile, _) = fixture_profile(&root, &unused_server.endpoint);
    select_profile(&hubu_home, &profile);
    let server = Server::start(1);

    let output = clean_command(&hubu_home)
        .env("HUBU_AUTH_TOKEN", "manual-auth")
        .args(["--url", &server.endpoint, "health"])
        .output()
        .unwrap();
    assert_success(&output);
    let requests = server.finish();
    assert!(!requests[0].contains("Authorization:"));
}

#[test]
fn active_default_profile_is_used_without_an_explicit_selection() {
    let root = tempfile::tempdir().unwrap();
    let hubu_home = root.path().join("hubu-home");
    let server = Server::start(1);
    write_active_handoff(
        &hubu_home.join("stacks/default"),
        &server.endpoint,
        &root.path().join("credentials"),
    );

    let output = stale_environment(clean_command(&hubu_home).args(["health"]))
        .output()
        .unwrap();
    assert_success(&output);
    let requests = server.finish();
    assert!(!requests[0].contains("Authorization:"));
}

#[test]
fn missing_selected_handoff_fails_closed_but_local_commands_still_work() {
    let root = tempfile::tempdir().unwrap();
    let hubu_home = root.path().join("hubu-home");
    let profile = root.path().join("incomplete-profile");
    initialized_profile(&profile);
    select_profile(&hubu_home, &profile);

    let remote = stale_environment(clean_command(&hubu_home).args(["health"]))
        .output()
        .unwrap();
    assert!(!remote.status.success());
    let error = String::from_utf8_lossy(&remote.stderr);
    assert!(error.contains("selected stack profile"), "{error}");
    assert!(error.contains("explicit `--url`"), "{error}");

    let policy = root.path().join("policy.yaml");
    let local = stale_environment(
        clean_command(&hubu_home)
            .args(["policy", "new-template", "--path"])
            .arg(&policy),
    )
    .output()
    .unwrap();
    assert_success(&local);
    assert!(policy.is_file());
}

#[test]
fn legacy_environment_is_preserved_when_no_active_profile_exists() {
    let root = tempfile::tempdir().unwrap();
    let server = Server::start(1);
    let output = clean_command(root.path())
        .env("HUBU_URL", &server.endpoint)
        .env("HUBU_AUTH_TOKEN", "legacy-auth")
        .arg("health")
        .output()
        .unwrap();
    assert_success(&output);
    let requests = server.finish();
    assert!(!requests[0].contains("Authorization:"));
}

fn watch_response(status: &'static str, body: String) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let request = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        loop {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
            if request.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        String::from_utf8(request).unwrap()
    });
    (endpoint, request)
}

#[test]
fn watch_once_uses_selected_profile_without_human_capabilities() {
    let root = tempfile::tempdir().unwrap();
    let hubu_home = root.path().join("watch-home");
    let body = serde_json::to_string(&json!({"schema_version":"hubu-watch-v1", "observed_at":"2026-10-08T03:12:07Z", "currency":"usd", "rows":[{"agent_id":"agt_watch", "name":"image-agent", "currency":"usd", "budget_count":1,"budget_id":"bgt_watch", "limit":{"units":"2000000","scale":6,"currency":"usd"},"available":{"units":"1920000","scale":6,"currency":"usd"},"frozen":{"units":"80000","scale":6,"currency":"usd"},"consumed":{"units":"0","scale":6,"currency":"usd"}}],"recent_events":[{"id":"decision", "created_at":"2026-10-08T03:12:05Z", "agent_id":"agt_watch", "agent_name":"image-agent", "provider":{"id":"provider:black-forest-labs:flux","display_name":"Black Forest Labs FLUX"},"rule_ids":["draft_images"],"status":"claimed", "reserved":{"units":"80000","scale":6,"currency":"usd"}}]})).unwrap();
    let (endpoint, requests) = watch_response("200 OK", body);
    let (profile, _) = fixture_profile(&root, &endpoint);
    select_profile(&hubu_home, &profile);
    let token = hubu_core::agent_credential::format_credential(
        hubu_core::agent_credential::CredentialKind::Agent,
        &[13; 48],
    );
    let agent = root.path().join("watch.token");
    fs::write(&agent, &token).unwrap();
    let output = stale_environment(clean_command(&hubu_home).args(["watch", "--once"]))
        .env("HUBU_AGENT_CREDENTIAL_FILE", agent)
        .output()
        .unwrap();
    assert_success(&output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("FLUX"));
    assert!(stdout.contains("draft_images"));
    assert!(stdout.contains("reserved $0.08"));
    assert!(stdout.contains("free $1.92"));
    assert!(!stdout.contains('\u{001b}'));
    assert!(stdout.lines().all(|line| line.chars().count() <= 70));
    let request = requests.join().unwrap().to_ascii_lowercase();
    assert!(request.starts_with("get /watch?currency=usd http/1.1"));
    assert!(request.contains(&format!("authorization: bearer {token}")));
    assert!(!request.contains("approval"));
    assert!(!request.contains("reconciliation"));
    assert!(!request.contains("stale-"));
}

#[test]
fn owner_watch_uses_the_profile_owner_with_or_without_an_agent_credential() {
    let root = tempfile::tempdir().unwrap();
    let hubu_home = root.path().join("watch-home");
    let agent_file = root.path().join("design.token");
    let agent_token = hubu_core::agent_credential::format_credential(
        hubu_core::agent_credential::CredentialKind::Agent,
        &[14; 48],
    );
    fs::write(&agent_file, agent_token).unwrap();
    let snapshot = json!({
        "schema_version": "hubu-watch-v1",
        "currency": "usd",
        "rows": [
            {"agent_id":"agt_design", "name":"design"},
            {"agent_id":"agt_research", "name":"research"}
        ],
        "recent_events": [
            {"agent_id":"agt_design", "agent_name":"design", "rule_ids":["design_rule"]},
            {"agent_id":"agt_research", "agent_name":"research", "rule_ids":["research_rule"]}
        ]
    });
    for filter in [None, Some("design")] {
        let (endpoint, request) = watch_response("200 OK", snapshot.to_string());
        let (profile, _) = fixture_profile(&root, &endpoint);
        select_profile(&hubu_home, &profile);
        let mut command = clean_command(&hubu_home);
        stale_environment(&mut command).args(["watch", "--owner", "--once"]);
        if let Some(name) = filter {
            command
                .env("HUBU_AGENT_CREDENTIAL_FILE", &agent_file)
                .args(["--agent", name]);
        }
        let output = command.output().unwrap();
        assert_success(&output);
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("design_rule"), "{stdout}");
        assert_eq!(
            stdout.contains("research_rule"),
            filter.is_none(),
            "{stdout}"
        );
        assert_eq!(stdout.contains("2 agents"), filter.is_none(), "{stdout}");
        let request = request.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /watch?currency=usd http/1.1"));
        assert!(request.contains("authorization: bearer profile-auth\r\n"));
    }
}

#[test]
fn missing_watch_credentials_fail_in_the_selected_mode() {
    let root = tempfile::tempdir().unwrap();
    let command = || {
        let mut command = clean_command(root.path());
        command
            .current_dir(root.path())
            .args(["--url", "http://127.0.0.1:1", "watch", "--once"]);
        command
    };
    let agent = command().env("HUBU_AUTH_TOKEN", "owner").output().unwrap();
    assert!(!agent.status.success());
    let error = String::from_utf8_lossy(&agent.stderr);
    assert!(
        error.contains("HUBU_AGENT_CREDENTIAL_FILE") && error.contains("watch --owner"),
        "{error}"
    );

    let owner = command().arg("--owner").output().unwrap();
    assert!(!owner.status.success());
    assert!(String::from_utf8_lossy(&owner.stderr).contains("requires an owner credential"));
}

#[test]
fn watch_returns_the_selected_credentials_rejection() {
    let root = tempfile::tempdir().unwrap();
    let agent_file = root.path().join("agent.token");
    let agent = hubu_core::agent_credential::format_credential(
        hubu_core::agent_credential::CredentialKind::Agent,
        &[15; 48],
    );
    fs::write(&agent_file, &agent).unwrap();
    for (flags, expected, status) in [
        (&[][..], agent.as_str(), "403 Forbidden"),
        (&["--owner"][..], "manual-owner", "401 Unauthorized"),
    ] {
        let (endpoint, request) = watch_response(status, "{}".into());
        let output = clean_command(root.path())
            .env("HUBU_AUTH_TOKEN", "manual-owner")
            .env("HUBU_AGENT_CREDENTIAL_FILE", &agent_file)
            .args(["--url", &endpoint, "watch", "--once"])
            .args(flags)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(status));
        assert!(output.stdout.is_empty());
        let request = request.join().unwrap().to_ascii_lowercase();
        assert!(request.contains(&format!("authorization: bearer {expected}\r\n")));
    }
}

#[test]
fn cli_spend_binds_its_session_and_preserves_legacy_retry_payload() {
    use hubu_core::agent_credential::{format_credential, CredentialKind};
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("agent.token");
    let token = format_credential(CredentialKind::Agent, &[32; 48]);
    fs::write(&file, &token).unwrap();
    for command in [vec!["spend"], vec!["spend", "authorize"]] {
        let server = Server::start(3);
        let output = clean_command(root.path())
            .env("HUBU_AGENT_CREDENTIAL_FILE", &file)
            .args(["--url", &server.endpoint])
            .args(&command)
            .args([
                "--account-id",
                "aga_example",
                "--operation-key",
                "legacy-operation",
                "--amount",
                "5",
                "--reason",
                "Legacy CLI reason",
            ])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stderr).contains("captured"));
        let requests = server.finish();
        assert!(requests
            .iter()
            .all(|request| request.contains(&format!("Authorization: Bearer {token}\r\n"))));
        assert!(requests[0].starts_with("POST /agents/sessions "));
        assert!(requests[1].starts_with(&format!("POST /{} ", command.join("/"))));
        assert!(requests[2].starts_with("POST /agents/sessions/end "));
        assert!(requests[1..]
            .iter()
            .all(|request| request.contains("Hubu-Session: ags_fixture\r\n")));
        let (_, body) = requests[1].split_once("\r\n\r\n").unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(body)
            .unwrap()
            .get("task_id")
            .is_none());
    }
}
