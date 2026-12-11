use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tempfile::tempdir;

#[test]
fn managed_server_keeps_successful_probes_quiet_and_writes_events_once() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let logs = root.path().join("logs");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&logs).unwrap();
    for name in ["auth", "agent"] {
        fs::write(root.path().join(name), format!("{name}-token")).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["auth", "agent"] {
            fs::set_permissions(root.path().join(name), fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = listener.local_addr().unwrap();
    drop(listener);

    let log_path = logs.join("hubu.jsonl");
    let config_path = root.path().join("hubu-launch.json");
    fs::write(
        &config_path,
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "listen": listen,
            "database_path": state.join("hubu.sqlite3"),
            "log_file": log_path,
            "auth_token_file": root.path().join("auth"),
            "agent_token_file": root.path().join("agent")
        }))
        .unwrap(),
    )
    .unwrap();
    let stderr_path = logs.join("hubu-server.stderr.log");
    let launcher_stderr = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&stderr_path)
        .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hubu-server"))
        .args(["serve", "--config"])
        .arg(&config_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(launcher_stderr))
        .spawn()
        .unwrap();

    let (hubu, gongbu) = stack_bootstrap::generate().unwrap();
    hubu.write(child.stdin.take().unwrap()).unwrap();
    let token = gongbu.executor_token();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let accepting = try_get(listen, "/health", None)
            .is_some_and(|response| response.starts_with("HTTP/1.1 200 OK"));
        let listening_logged = fs::read_to_string(&log_path)
            .is_ok_and(|contents| contents.contains("\"event\":\"server_listening\""));
        if accepting && listening_logged {
            break;
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "managed Hubu exited early"
        );
        assert!(Instant::now() < deadline, "managed Hubu did not start");
        thread::sleep(Duration::from_millis(20));
    }

    let idle_log = fs::read(&log_path).unwrap();
    for _ in 0..3 {
        for target in [
            "/health",
            "/version",
            "/spend/executor/reconciliation?operational_probe=gongbu_credential_check",
        ] {
            let response = get(
                listen,
                target,
                target.starts_with("/spend").then_some(token.as_str()),
            );
            assert!(response.starts_with("HTTP/1.1 200 OK"));
        }
    }
    assert_eq!(
        fs::read(&log_path).unwrap(),
        idle_log,
        "healthy Gongbu compatibility cycles must not grow the managed log"
    );

    let response = get(listen, "/agents", Some("auth-token"));
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    let response = get(
        listen,
        "/spend/executor/reconciliation?operational_probe=gongbu_credential_check",
        Some("wrong-token"),
    );
    assert!(response.starts_with("HTTP/1.1 401 Unauthorized"));

    child.kill().unwrap();
    child.wait().unwrap();

    let events = fs::read_to_string(&log_path)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect::<Vec<_>>();
    for event in ["log_file_configured", "server_starting", "server_listening"] {
        assert_eq!(
            events
                .iter()
                .filter(|candidate| candidate["event"].as_str() == Some(event))
                .count(),
            1,
            "managed structured event `{event}` was duplicated: {events:?}"
        );
    }
    for event in ["http_request_started", "http_request_finished"] {
        assert_eq!(
            events
                .iter()
                .filter(|candidate| candidate["event"].as_str() == Some(event))
                .count(),
            1,
            "only the ordinary agent-list read should emit `{event}`: {events:?}"
        );
    }
    let started = event(&events, "http_request_started");
    assert_eq!(started["fields"]["method"], "GET");
    assert_eq!(started["fields"]["path"], "/agents");
    let finished = event(&events, "http_request_finished");
    assert_eq!(finished["fields"]["method"], "GET");
    assert_eq!(finished["fields"]["path"], "/agents");
    assert_eq!(finished["fields"]["status"], 200);
    assert_eq!(
        events
            .iter()
            .filter(|candidate| candidate["event"] == "http_request_credential_refused")
            .count(),
        1
    );
    let unauthorized = event(&events, "http_request_credential_refused");
    assert_eq!(unauthorized["fields"]["method"], "GET");
    assert_eq!(
        unauthorized["fields"]["path"],
        "/spend/executor/reconciliation"
    );
    assert_eq!(
        events
            .iter()
            .filter(|candidate| candidate["event"] == "http_probe_failed")
            .count(),
        1
    );
    let failed_probe = event(&events, "http_probe_failed");
    assert_eq!(failed_probe["fields"]["method"], "GET");
    assert_eq!(
        failed_probe["fields"]["path"],
        "/spend/executor/reconciliation"
    );
    assert!(!fs::read_to_string(&log_path)
        .unwrap()
        .contains(token.as_str()));
    assert_eq!(failed_probe["fields"]["status"], 401);
    assert!(fs::read_to_string(stderr_path).unwrap().is_empty());
}

fn get(listen: std::net::SocketAddr, target: &str, bearer: Option<&str>) -> String {
    try_get(listen, target, bearer).expect("server should answer request")
}

fn try_get(listen: std::net::SocketAddr, target: &str, bearer: Option<&str>) -> Option<String> {
    let mut stream = TcpStream::connect(listen).ok()?;
    let scheme = if target.starts_with("/spend/executor/") {
        "Hubu-Executor"
    } else {
        "Bearer"
    };
    let authorization = bearer
        .map(|token| format!("Authorization: {scheme} {token}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: localhost\r\n{authorization}Connection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

fn event<'a>(events: &'a [Value], name: &str) -> &'a Value {
    events
        .iter()
        .find(|candidate| candidate["event"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("missing `{name}` event: {events:?}"))
}

#[test]
fn missing_or_wrong_bootstrap_stops_before_startup() {
    let root = tempdir().unwrap();
    for frame in [Vec::new(), b"wrong-version".to_vec(), {
        let mut bytes = Vec::new();
        stack_bootstrap::generate()
            .unwrap()
            .1
            .write(&mut bytes)
            .unwrap();
        bytes
    }] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hubu-server"))
            .arg("127.0.0.1:0")
            .current_dir(root.path())
            .env_clear()
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&frame).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("bootstrap_invalid"));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[test]
fn fresh_start_revokes_prior_executor_without_exposing_it() {
    let root = tempdir().unwrap();
    let mut previous = None;
    for _ in 0..2 {
        let listen = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (hubu, gongbu) = stack_bootstrap::generate().unwrap();
        let token = gongbu.executor_token();
        let mut child = Command::new(env!("CARGO_BIN_EXE_hubu-server"))
            .arg(listen.to_string())
            .current_dir(root.path())
            .env_clear()
            .env("HUBU_AUTH_TOKEN", "test-owner-bearer")
            .env("HUBU_OWNER_PRESENCE_PROVIDER", "fixture")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        hubu.write(child.stdin.take().unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while try_get(listen, "/health", None).is_none() {
            assert!(child.try_wait().unwrap().is_none() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        let probe = "/spend/executor/reconciliation?operational_probe=gongbu_credential_check";
        let accepted = get(listen, probe, Some(&token));
        let refused = previous
            .as_ref()
            .map(|old: &zeroize::Zeroizing<String>| get(listen, probe, Some(old)));
        let listing = Command::new("ps")
            .args(["eww", "-p", &child.id().to_string(), "-o", "command="])
            .output()
            .unwrap();
        child.kill().unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(accepted.starts_with("HTTP/1.1 200"));
        if let Some(refused) = refused {
            assert!(refused.contains("executor_credential_invalid"));
        }
        assert!(listing.status.success() && !listing.stdout.is_empty());
        for data in [listing.stdout, output.stderr].into_iter().chain(
            fs::read_dir(root.path())
                .unwrap()
                .map(|file| fs::read(file.unwrap().path()).unwrap()),
        ) {
            assert!(!data.windows(token.len()).any(|w| w == token.as_bytes()));
        }
        previous = Some(token);
    }
}
