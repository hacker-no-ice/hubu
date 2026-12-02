//! Owner commands for per-agent credentials (v0.3.1 spec, sections 5.5 and
//! 5.6): confirm pending agents, revoke a credential, and rotate one into the
//! agent's credential file. Each is one owner action behind one dialog.
use super::*;
use hubu_core::agent_credential::{format_credential, parse_credential, CredentialKind};

pub(super) fn confirm(client: &CliContext, mut args: Vec<String>) -> Result<()> {
    if take_help(&mut args) {
        print_agent_help();
        return Ok(());
    }
    let pending = take_flag(&mut args, "--pending");
    let mut agent_ids = Vec::new();
    while let Some(id) = take_value(&mut args, "--agent-id") {
        validate_public_agent_id(&id)?;
        agent_ids.push(id);
    }
    ensure_no_args(args)?;
    if pending != agent_ids.is_empty() {
        bail!("usage: hubu agent confirm --agent-id ID [--agent-id ID ...] | hubu agent confirm --pending");
    }
    if pending {
        let listed = get_owner_json(client, "/agents")?;
        agent_ids = agents_in(&listed)?
            .iter()
            .filter(|agent| agent["credential_status"].as_str() == Some("pending"))
            .map(|agent| string_at(agent, "agent_id").map(str::to_owned))
            .collect::<Result<_>>()?;
        if agent_ids.is_empty() {
            println!(
                "{}",
                terminal::stdout().muted("No agents are waiting for confirmation.")
            );
            return Ok(());
        }
    }
    let response = post_owner_action(client, "/agents/confirm", json!({ "agent_ids": agent_ids }))?;
    let confirmed = agents_in(&response)?;
    if confirmed.len() != agent_ids.len()
        || confirmed
            .iter()
            .zip(&agent_ids)
            .any(|(agent, id)| agent["agent_id"].as_str() != Some(id))
    {
        bail!("server confirmed a different set of agents than requested");
    }
    println!(
        "{}",
        terminal::stdout().success(format!(
            "Confirmed {} agent{}",
            confirmed.len(),
            if confirmed.len() == 1 { "" } else { "s" }
        ))
    );
    for agent in confirmed {
        println!(
            "  {}: credential {}",
            string_at(agent, "agent_id")?,
            string_at(agent, "credential_status")?
        );
    }
    Ok(())
}

pub(super) fn revoke(client: &CliContext, mut args: Vec<String>) -> Result<()> {
    if take_help(&mut args) {
        print_agent_help();
        return Ok(());
    }
    let agent_id = take_required(&mut args, "--agent-id")?;
    ensure_no_args(args)?;
    validate_public_agent_id(&agent_id)?;
    let response = post_owner_action(
        client,
        "/agents/credential/revoke",
        json!({ "agent_id": agent_id }),
    )?;
    if string_at(&response, "agent_id")? != agent_id {
        bail!("server revoked a different agent's credential than requested");
    }
    println!("{}", terminal::stdout().success("Credential revoked"));
    println!("  agent_id: {agent_id}");
    println!(
        "  credential: {}",
        string_at(&response, "credential_status")?
    );
    // Rotate needs an active credential; a revoked agent comes back by
    // registering again (spec 5.7).
    println!("  Budget, ledger and ids stay. To bring the agent back, delete its credential");
    println!("  file and restart its MCP server; it registers again and waits for");
    println!("  `hubu agent confirm`. If that registration is refused, run");
    println!("  `hubu init <harness> --agent <role>` first.");
    Ok(())
}

/// Mints a new secret, has Hubu activate its hash and revoke the old one, and
/// only then moves it into the agent's credential file. A refused rotation
/// leaves the old file untouched.
pub(super) fn rotate(client: &CliContext, mut args: Vec<String>) -> Result<()> {
    if take_help(&mut args) {
        print_agent_help();
        return Ok(());
    }
    let agent_id = take_required(&mut args, "--agent-id")?;
    let explicit_file = take_value(&mut args, "--credential-file").map(PathBuf::from);
    ensure_no_args(args)?;
    validate_public_agent_id(&agent_id)?;
    let credential_file = match explicit_file {
        Some(path) => absolute_path(&path)?,
        None => default_credential_file(client, &agent_id)?,
    };
    // Held until the new secret is in place, so a second rotation of the same
    // file cannot replace this one's staged secret while it waits.
    let _rotation = lock_credential_file(&credential_file)?;
    let staged = staged_path(&credential_file);
    let token = mint_staged(&staged)?;
    let parsed = parse_credential(&token).expect("minted agent credential parses");
    let result = post_owner_action(
        client,
        "/agents/credential/rotate",
        json!({
            "agent_id": agent_id,
            "credential_id": parsed.credential_id,
            "verification_hash": parsed.verification_hash(),
        }),
    );
    let response = match result {
        Ok(response) => response,
        Err(error) if error.downcast_ref::<HttpApplicationError>().is_some() => {
            let _ = fs::remove_file(&staged);
            return Err(error);
        }
        Err(error) => {
            return Err(error.context(format!(
                "the rotation outcome is unknown; the new credential is kept at {}. If `hubu agent list` shows the credential active and the agent is refused, move that file over {}; otherwise run `hubu agent rotate` again",
                staged.display(),
                credential_file.display()
            )));
        }
    };
    if string_at(&response, "agent_id")? != agent_id
        || string_at(&response, "credential_id")? != parsed.credential_id
    {
        bail!(
            "server rotated a different credential than requested; the new credential is kept at {}",
            staged.display()
        );
    }
    fs::rename(&staged, &credential_file).with_context(|| {
        format!(
            "Hubu activated the new credential but it could not be moved into place; move {} over {}",
            staged.display(),
            credential_file.display()
        )
    })?;
    println!("{}", terminal::stdout().success("Credential rotated"));
    println!("  agent_id: {agent_id}");
    println!(
        "  credential: {}",
        string_at(&response, "credential_status")?
    );
    println!("  file: {}", credential_file.display());
    println!("  Restart the agent's MCP server so it presents the new credential.");
    Ok(())
}

fn agents_in(response: &Value) -> Result<&Vec<Value>> {
    response
        .get("agents")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("server response missing `agents`"))
}

/// The file `hubu init <harness> --agent <role>` set up for this agent.
fn default_credential_file(client: &CliContext, agent_id: &str) -> Result<PathBuf> {
    let listed = get_owner_json(client, "/agents")?;
    let agent = agents_in(&listed)?
        .iter()
        .find(|agent| agent["agent_id"].as_str() == Some(agent_id))
        .ok_or_else(|| anyhow!("no agent {agent_id} for this owner"))?;
    let harness = agent["harness"].as_str().unwrap_or("codex");
    // `role` falls back to the display name for an agent registered without
    // one; only `configured_role` says a role was registered.
    let role = agent["configured_role"].as_str();
    if harness != "codex" && role.is_none() {
        bail!("{agent_id} has no role; pass --credential-file PATH");
    }
    let owner_id = string_at(agent, "owner_user_id")?;
    if !owner_id.strip_prefix("usr_").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    }) {
        bail!("server returned an invalid owner public id");
    }
    harness_setup::agent_credential_file(harness, owner_id, role)
}

fn staged_path(credential_file: &Path) -> PathBuf {
    let mut name = credential_file
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".rotating");
    credential_file.with_file_name(name)
}

fn create_credential_folder(file: &Path) -> Result<()> {
    if let Some(parent) = file.parent() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(parent)
            .context("create the agent credential folder")?;
    }
    Ok(())
}

/// Takes `<credential file>.lock`, the lock the MCP server's first start also
/// takes. A holder that lets go within a couple of seconds is waited for: a
/// child process forked elsewhere can hold the lock until it execs. A real
/// rotation or first start holds it far longer, and is refused.
fn lock_credential_file(credential_file: &Path) -> Result<fs::File> {
    lock_credential_file_within(credential_file, std::time::Duration::from_secs(2))
}

fn lock_credential_file_within(
    credential_file: &Path,
    patience: std::time::Duration,
) -> Result<fs::File> {
    create_credential_folder(credential_file)?;
    let mut name = credential_file
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".lock");
    let path = credential_file.with_file_name(name);
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let lock = options
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let deadline = std::time::Instant::now() + patience;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(fs::TryLockError::WouldBlock) => bail!(
                "another rotation or MCP first start is changing {}; run this again once it finishes",
                credential_file.display()
            ),
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("lock {}", path.display()))
            }
        }
    }
}

fn mint_staged(staged: &Path) -> Result<String> {
    let mut entropy = [0_u8; 48];
    getrandom::fill(&mut entropy).map_err(|e| anyhow!("generate agent credential: {e}"))?;
    let token = format_credential(CredentialKind::Agent, &entropy);
    create_credential_folder(staged)?;
    // A leftover from an interrupted rotation is replaced: its hash was
    // either never activated or is reported by the error that kept it.
    let _ = fs::remove_file(staged);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(staged)
        .context("write the new agent credential")?;
    file.write_all(format!("{token}\n").as_bytes())
        .and_then(|()| file.sync_all())
        .context("write the new agent credential")?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    type Seen = std::thread::JoinHandle<Vec<(String, String, Value)>>;

    /// Answers each connection from `responses` in order and returns what it
    /// saw as (method, path, body).
    fn scripted_server(responses: Vec<(u16, Value)>) -> (CliContext, Seen) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = String::new();
                stream.read_to_string(&mut raw).unwrap();
                let (head, request_body) = raw.split_once("\r\n\r\n").unwrap();
                let mut line = head.lines().next().unwrap().split_whitespace();
                let method = line.next().unwrap().to_owned();
                let path = line.next().unwrap().to_owned();
                let request_body = if request_body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_str(request_body).unwrap()
                };
                // "ECHO" stands for the credential id the request sent.
                let mut body = body;
                if body["credential_id"] == "ECHO" {
                    body["credential_id"] = request_body["credential_id"].clone();
                }
                seen.push((method, path, request_body));
                let body = body.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            seen
        });
        let client = CliContext::new(
            Some(format!("http://{address}")),
            std::env::temp_dir().join("hubu-cli-unit-test-home"),
        );
        (client, server)
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn confirm_pending_confirms_every_waiting_agent_in_one_action() {
        let (client, server) = scripted_server(vec![
            (
                200,
                json!({"agents": [
                    {"agent_id": "agt_aaa1", "credential_status": "pending"},
                    {"agent_id": "agt_bbb2", "credential_status": "active"},
                    {"agent_id": "agt_ccc3", "credential_status": "pending"},
                ]}),
            ),
            (
                200,
                json!({"agents": [
                    {"agent_id": "agt_aaa1", "credential_status": "active"},
                    {"agent_id": "agt_ccc3", "credential_status": "active"},
                ]}),
            ),
        ]);
        confirm(&client, args(&["--pending"])).unwrap();
        let seen = server.join().unwrap();
        assert_eq!(seen[0].0, "GET");
        assert_eq!(seen[0].1, "/agents");
        assert_eq!(seen[1].1, "/agents/confirm");
        assert_eq!(seen[1].2, json!({"agent_ids": ["agt_aaa1", "agt_ccc3"]}));
    }

    #[test]
    fn confirm_and_revoke_validate_their_arguments() {
        let client = CliContext::new(
            Some("http://127.0.0.1:9".to_string()),
            std::env::temp_dir().join("hubu-cli-unit-test-home"),
        );
        assert!(confirm(&client, args(&[]))
            .unwrap_err()
            .to_string()
            .contains("usage"));
        assert!(
            confirm(&client, args(&["--pending", "--agent-id", "agt_a1"]))
                .unwrap_err()
                .to_string()
                .contains("usage")
        );
        assert!(confirm(&client, args(&["--agent-id", "design"]))
            .unwrap_err()
            .to_string()
            .contains("public agent ID"));
        assert!(revoke(&client, args(&[]))
            .unwrap_err()
            .to_string()
            .contains("--agent-id"));
    }

    #[test]
    fn revoke_sends_only_the_agent_id() {
        let (client, server) = scripted_server(vec![(
            200,
            json!({"agent_id": "agt_aaa1", "credential_id": "x", "credential_status": "revoked"}),
        )]);
        revoke(&client, args(&["--agent-id", "agt_aaa1"])).unwrap();
        let seen = server.join().unwrap();
        assert_eq!(seen[0].1, "/agents/credential/revoke");
        assert_eq!(seen[0].2, json!({"agent_id": "agt_aaa1"}));
    }

    #[test]
    fn rotate_writes_the_new_secret_only_after_hubu_activates_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hubu-design").join("agent.token");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "hubu_agent_old\n").unwrap();

        // Refused: the old file stays and nothing is left behind.
        let (client, server) = scripted_server(vec![(
            409,
            json!({"error": "the agent has no active credential", "error_code": "agent_not_active"}),
        )]);
        let error = rotate(
            &client,
            vec![
                "--agent-id".into(),
                "agt_aaa1".into(),
                "--credential-file".into(),
                file.display().to_string(),
            ],
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("no active credential"),
            "{error:#}"
        );
        server.join().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "hubu_agent_old\n");
        assert!(!staged_path(&file).exists());

        // Accepted: the file holds a secret whose hash is the one sent.
        let (client, server) = scripted_server(vec![(
            200,
            json!({"agent_id": "agt_aaa1", "credential_id": "ECHO", "credential_status": "active"}),
        )]);
        rotate(
            &client,
            vec![
                "--agent-id".into(),
                "agt_aaa1".into(),
                "--credential-file".into(),
                file.display().to_string(),
            ],
        )
        .unwrap();
        let seen = server.join().unwrap();
        assert_eq!(seen[0].1, "/agents/credential/rotate");
        let written = fs::read_to_string(&file).unwrap();
        let parsed = parse_credential(written.trim()).unwrap();
        assert_eq!(parsed.kind, CredentialKind::Agent);
        assert_eq!(seen[0].2["credential_id"], parsed.credential_id);
        assert_eq!(seen[0].2["verification_hash"], parsed.verification_hash());
        assert!(!seen[0].2.to_string().contains(written.trim()));
        assert!(!staged_path(&file).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // A reply naming another credential is refused and the staged
        // secret is kept for recovery; the current file is untouched.
        let (client, server) = scripted_server(vec![(
            200,
            json!({"agent_id": "agt_aaa1", "credential_id": "other", "credential_status": "active"}),
        )]);
        let error = rotate(
            &client,
            vec![
                "--agent-id".into(),
                "agt_aaa1".into(),
                "--credential-file".into(),
                file.display().to_string(),
            ],
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(
            error.to_string().contains("different credential"),
            "{error}"
        );
        assert!(staged_path(&file).exists());
        assert_eq!(fs::read_to_string(&file).unwrap(), written);
    }

    #[test]
    fn rotate_defaults_to_the_file_hubu_init_set_up() {
        // `role` is the display name when no role was registered; only
        // `configured_role` decides the path.
        let (client, server) = scripted_server(vec![
            (
                200,
                json!({"agents": [{
                    "agent_id": "agt_aaa1",
                    "harness": "claude",
                    "role": "design",
                    "configured_role": "design",
                    "owner_user_id": "usr_owner1",
                }]}),
            ),
            (
                200,
                json!({"agents": [{
                    "agent_id": "agt_bbb2",
                    "harness": "codex",
                    "role": "codex-workspace",
                    "owner_user_id": "usr_owner1",
                }]}),
            ),
            (
                200,
                json!({"agents": [{
                    "agent_id": "agt_ccc3",
                    "harness": "claude",
                    "role": "claude-workspace",
                    "owner_user_id": "usr_owner1",
                }]}),
            ),
        ]);
        let design = default_credential_file(&client, "agt_aaa1").unwrap();
        let roleless_codex = default_credential_file(&client, "agt_bbb2").unwrap();
        let roleless_claude = default_credential_file(&client, "agt_ccc3").unwrap_err();
        server.join().unwrap();
        assert!(
            design.ends_with("hubu/usr_owner1/hubu-design/agent.token"),
            "{}",
            design.display()
        );
        assert!(design.is_absolute());
        assert!(
            roleless_codex.ends_with("hubu/usr_owner1/hubu/agent.token"),
            "{}",
            roleless_codex.display()
        );
        assert!(
            roleless_claude.to_string().contains("--credential-file"),
            "{roleless_claude}"
        );
    }

    #[test]
    fn a_second_rotation_of_the_same_file_is_refused_while_the_first_runs() {
        let dir =
            std::env::temp_dir().join(format!("hubu-cli-rotation-lock-{}", std::process::id()));
        let file = dir.join("agent.token");
        let first = lock_credential_file(&file).unwrap();
        let second =
            lock_credential_file_within(&file, std::time::Duration::from_millis(100)).unwrap_err();
        assert!(second.to_string().contains("another rotation"), "{second}");
        drop(first);
        lock_credential_file(&file).unwrap();
        fs::remove_dir_all(dir).ok();
    }
}
