//! Configure the process that owns a single role. Only the registration secret
//! is minted here. The agent secret belongs to the first-start MCP lifecycle.
use super::*;
use hubu_core::agent_credential::{format_credential, parse_credential, CredentialKind};
use hubu_core::registration::valid_registration_slug;
use serde::Serialize;

#[derive(Serialize)]
struct Launch {
    command: PathBuf,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

const HELP: &str = "hubu init codex|claude|tunnel [--agent ROLE] [--stack-profile DIR] [--dry-run]
  --agent ROLE       One role per launch entry. Omit only for the legacy Codex identity.
  --scope SCOPE      Claude Code scope: local (default), project or user.
  --config FILE      Codex config.toml destination.
  --force            Replace a conflicting unmanaged Codex table.
  --mcp-server FILE  Unified MCP binary for a manually configured stack.
  --token-file FILE  Existing owner credential for recording a registration hash.
  --mcp-state-file FILE       Operation registry for this role.
  --operation-key-db FILE     Optional absolute preallocation database.
  --gongbu-endpoint URL --gongbu-token-file FILE   Optional executor connection.
  --dry-run          Print the entry or launcher without changing the stack or files.";

const AGENT_CREDENTIAL_FILE_NAME: &str = "agent.token";

/// Where `hubu init <harness>` keeps that harness's Hubu files.
fn harness_home(harness: &str) -> PathBuf {
    match harness {
        "codex" => codex_home(),
        "claude" => claude_dir(),
        _ => home_dir().join(".local/state/hubu-tunnel"),
    }
}

/// The credential file `hubu init <harness> [--agent ROLE]` points the role's
/// MCP entry at: `<harness home>/hubu/<owner>/<entry>/agent.token`, where the
/// entry is `hubu-<role>`, or `hubu` for the role-less Codex identity.
pub(super) fn agent_credential_file(
    harness: &str,
    owner_id: &str,
    role: Option<&str>,
) -> Result<PathBuf> {
    if !valid_registration_slug(harness) || role.is_some_and(|r| !valid_registration_slug(r)) {
        bail!("harness and role must be lowercase slugs beginning with a letter");
    }
    let entry = role
        .map(|r| format!("hubu-{r}"))
        .unwrap_or_else(|| "hubu".into());
    Ok(absolute_path(&harness_home(harness))?
        .join("hubu")
        .join(owner_id)
        .join(entry)
        .join(AGENT_CREDENTIAL_FILE_NAME))
}

/// Named roles configured by init keep their operation registry next to agent.token.
pub(crate) fn named_role_registry(credential_file: &Path) -> Option<PathBuf> {
    let dir = credential_file.parent()?;
    let role = dir.file_name()?.to_str()?.strip_prefix("hubu-")?;
    let harness_files = dir.parent()?.parent()?;
    (credential_file.file_name()? == AGENT_CREDENTIAL_FILE_NAME
        && harness_files.file_name()? == "hubu"
        && valid_registration_slug(role))
    .then(|| dir.join("operations.sqlite3"))
}

fn option(args: &mut Vec<String>, key: &str) -> Result<Option<String>> {
    args.iter()
        .position(|arg| arg == key)
        .map(|index| take_global_option(args, index, key))
        .transpose()
}

pub(super) fn configure(client: &CliContext, harness: &str, mut args: Vec<String>) -> Result<()> {
    if take_help(&mut args) {
        println!("{HELP}");
        return Ok(());
    }
    let role = option(&mut args, "--agent")?;
    if role.as_deref().is_some_and(|r| !valid_registration_slug(r))
        || (role.is_none() && harness != "codex")
    {
        bail!("supply --agent ROLE as a 1 to 64 character lowercase slug beginning with a letter");
    }
    let name = role
        .as_ref()
        .map(|r| format!("hubu-{r}"))
        .unwrap_or_else(|| "hubu".into());
    let scope = option(&mut args, "--scope")?;
    if scope
        .as_deref()
        .is_some_and(|s| harness != "claude" || !matches!(s, "project" | "local" | "user"))
    {
        bail!("--scope project|local|user applies to Claude Code");
    }
    let scope = scope.as_deref().unwrap_or("local");
    let config = option(&mut args, "--config")?.map(PathBuf::from);
    let force = take_flag(&mut args, "--force");
    if (config.is_some() || force) && harness != "codex" {
        bail!("--config and --force apply to Codex");
    }
    let profile = option(&mut args, "--stack-profile")?.map(PathBuf::from);
    let server = option(&mut args, "--mcp-server")?.map(PathBuf::from);
    let owner = option(&mut args, "--token-file")?.map(PathBuf::from);
    let gongbu = option(&mut args, "--gongbu-endpoint")?;
    let gongbu_token = option(&mut args, "--gongbu-token-file")?.map(PathBuf::from);
    let state_path = option(&mut args, "--mcp-state-file")?.map(PathBuf::from);
    if role.is_some() && state_path.is_some() {
        bail!("named roles use their own operation registry; omit --mcp-state-file");
    }
    let key_db = option(&mut args, "--operation-key-db")?.map(PathBuf::from);
    if key_db.as_deref().is_some_and(|p| !p.is_absolute()) {
        bail!("--operation-key-db requires an absolute private path");
    }
    if args.iter().any(|arg| arg == "--agent-token-file") {
        bail!("per-role MCP setup chooses its own credential file; omit --agent-token-file");
    }
    let dry_run = take_flag(&mut args, "--dry-run");
    ensure_no_args(args)?;
    let manual = client.has_explicit_base_url()
        || server.is_some()
        || owner.is_some()
        || gongbu.is_some()
        || gongbu_token.is_some();
    let handoff = match profile {
        Some(_) if manual => {
            bail!("--stack-profile cannot be combined with manual connection options")
        }
        Some(path) => Some(stack::codex_handoff(&path, &client.hubu_home)?),
        None if !manual => stack::active_client_handoff(&client.hubu_home)?,
        None => None,
    };
    let endpoint = handoff
        .as_ref()
        .map(|h| h.hubu_endpoint.clone())
        .unwrap_or_else(|| client.legacy_base_url().into());
    let server = server
        .or_else(|| handoff.as_ref().map(|h| h.mcp_server.clone()))
        .unwrap_or_else(default_mcp_server_path);
    let command = absolute_existing_file(&server, mcp_server_bin_name())?;
    let legacy_state = if role.is_none() {
        handoff
            .as_ref()
            .map(|h| h.operation_state_path.clone())
            .or_else(|| env::var_os("HUBU_UNIFIED_OPERATION_STATE_PATH").map(PathBuf::from))
            .or_else(|| {
                owner
                    .clone()
                    .unwrap_or_else(default_codex_token_file_path)
                    .parent()
                    .map(|parent| parent.join("hubu-unified-operations.sqlite3"))
            })
    } else {
        None
    };
    let owner = owner.or_else(|| handoff.as_ref().map(|h| h.hubu_token_file.clone()));
    let gongbu = gongbu.or_else(|| handoff.as_ref().and_then(|h| h.gongbu_endpoint.clone()));
    let gongbu_token =
        gongbu_token.or_else(|| handoff.as_ref().and_then(|h| h.gongbu_token_file.clone()));
    if gongbu.is_some() != gongbu_token.is_some() {
        bail!("--gongbu-endpoint and --gongbu-token-file must be provided together");
    }
    let home = harness_home(harness);
    let target = CliContext::new(Some(endpoint.clone()), client.hubu_home.clone());
    if let Some(auth) = owner.or_else(|| {
        let fallback = default_codex_token_file_path();
        (env::var_os(AUTH_TOKEN_ENV).is_none() && fallback.exists()).then_some(fallback)
    }) {
        target
            .target
            .set(ClientTarget {
                base_url: endpoint.clone(),
                credentials: CredentialSources::ActiveProfile {
                    auth,
                    operation_state: None,
                },
            })
            .expect("fresh target");
    }
    let owner_id = if dry_run {
        "usr_FROM_RUNNING_STACK".to_owned()
    } else {
        let owner = get_owner_json(&target, "/registration/owner")
            .context("read the registered owner from the running stack")?;
        let id = string_at(&owner, "user_id")?;
        if !id.strip_prefix("usr_").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        }) {
            bail!("stack returned an invalid owner public id");
        }
        id.to_owned()
    };
    let root = absolute_path(&home)?.join("hubu").join(&owner_id);
    let role_dir = root.join(&name);
    let registration_file = root.join("registration.token");
    let agent_file = role_dir.join(AGENT_CREDENTIAL_FILE_NAME);
    let state = absolute_path(
        &state_path
            .or(legacy_state)
            .unwrap_or_else(|| role_dir.join("operations.sqlite3")),
    )?;
    let mut vars = BTreeMap::from([
        ("HUBU_REGISTRATION_HARNESS".into(), harness.into()),
        ("HUBU_REGISTRATION_OWNER_ID".into(), owner_id),
        (
            "HUBU_REGISTRATION_TOKEN_FILE".into(),
            registration_file.display().to_string(),
        ),
        ("HUBU_UNIFIED_HUBU_ENDPOINT".into(), endpoint.clone()),
        (
            "HUBU_UNIFIED_OPERATION_STATE_PATH".into(),
            state.display().to_string(),
        ),
        (
            "HUBU_UNIFIED_SAVE_FOLDERS_FILE".into(),
            save_folders::file_path(&client.hubu_home)?
                .display()
                .to_string(),
        ),
    ]);
    if let Some(role) = role {
        vars.insert("HUBU_REGISTRATION_ROLE".into(), role);
    }
    if let Some(key_db) = key_db {
        vars.insert(
            "HUBU_UNIFIED_OPERATION_KEY_DB".into(),
            key_db.display().to_string(),
        );
    }
    if let Some((url, path)) = gongbu.zip(gongbu_token) {
        let path = if dry_run {
            absolute_path(&path)?
        } else {
            absolute_existing_file_path(&path)?
        };
        vars.insert("HUBU_UNIFIED_GONGBU_ENDPOINT".into(), url);
        vars.insert(
            "HUBU_UNIFIED_GONGBU_BEARER_TOKEN_FILE".into(),
            path.display().to_string(),
        );
    }
    let launch = Launch {
        command,
        args: vec!["--credential-file".into(), agent_file.display().to_string()],
        env: vars,
    };
    let config = config.unwrap_or_else(default_codex_config_path);
    let launcher = role_dir.join("launch");
    if dry_run {
        println!("{}", render(harness, &name, &launch)?);
        return Ok(());
    }
    // Serialize same-harness installs even when they select different stacks
    // or roles: their entries may share a config and their bootstrap rotates.
    let mut private_dirs = fs::DirBuilder::new();
    private_dirs.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        private_dirs.mode(0o700);
    }
    private_dirs.create(&role_dir)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("hubu/setup.lock"))?;
    lock.lock()?;
    let output = render(harness, &name, &launch)?;
    record_bootstrap(&target, harness, &registration_file)?;
    match harness {
        "codex" => codex_mcp::write_role_config(&config, &name, &output, force)?,
        "claude" => install_claude(scope, &name, &launch)?,
        _ => atomic_launcher(&launcher, &output)?,
    }
    println!(
        "Configured {name} for {harness}. Agent credential file: {}",
        agent_file.display()
    );
    if harness == "tunnel" {
        println!(
            "Use {} as the tunnel-client --mcp-command.",
            launcher.display()
        );
    }
    Ok(())
}

/// Larger files are not harness MCP configs; skip them rather than read them.
const MAX_SCANNED_CONFIG_BYTES: u64 = 16 * 1024 * 1024;

/// The harness MCP configurations `hubu init` manages that still name the
/// shared v0.3.0 agent credential file (spec 11.4). Only paths are reported;
/// nothing is read from the credential itself.
pub(crate) fn configs_naming_shared_credential(shared: &Path) -> Vec<PathBuf> {
    let mut needles = vec![shared.display().to_string()];
    if let Ok(resolved) = fs::canonicalize(shared) {
        needles.push(resolved.display().to_string());
    }
    let global_claude = env::var_os("CLAUDE_CONFIG_DIR")
        .map(|dir| PathBuf::from(dir).join(".claude.json"))
        .unwrap_or_else(|| home_dir().join(".claude.json"));
    let mut candidates = vec![default_codex_config_path(), global_claude];
    if let Ok(cwd) = env::current_dir() {
        candidates.extend(cwd.ancestors().map(|dir| dir.join(".mcp.json")));
    }
    // Tunnel launchers: <tunnel home>/hubu/<owner>/<entry>/launch.
    let tunnel = harness_home("tunnel").join("hubu");
    for owner in fs::read_dir(&tunnel).into_iter().flatten().flatten() {
        for entry in fs::read_dir(owner.path()).into_iter().flatten().flatten() {
            candidates.push(entry.path().join("launch"));
        }
    }
    files_naming(candidates, &needles)
}

fn files_naming(mut candidates: Vec<PathBuf>, needles: &[String]) -> Vec<PathBuf> {
    candidates.sort();
    candidates.dedup();
    candidates
        .into_iter()
        .filter(|path| {
            fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_SCANNED_CONFIG_BYTES)
                && fs::read_to_string(path)
                    .is_ok_and(|text| needles.iter().any(|needle| text.contains(needle.as_str())))
        })
        .collect()
}

/// Claude Code MCP entries named `hubu` or `hubu-<role>` that `hubu init
/// claude` would not write for this stack: another command (an older binary or
/// a hand-written wrapper) or no per-agent `--credential-file`. Returns the
/// config file and entry name only; env values are never read out.
pub(crate) fn claude_entries_not_current(mcp_server: &Path) -> Vec<(PathBuf, String)> {
    let global = env::var_os("CLAUDE_CONFIG_DIR")
        .map(|dir| PathBuf::from(dir).join(".claude.json"))
        .unwrap_or_else(|| home_dir().join(".claude.json"));
    let mut candidates = vec![global];
    if let Ok(cwd) = env::current_dir() {
        candidates.extend(cwd.ancestors().map(|dir| dir.join(".mcp.json")));
    }
    entries_not_current_in(candidates, mcp_server)
}

fn entries_not_current_in(candidates: Vec<PathBuf>, mcp_server: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for path in candidates {
        if !fs::metadata(&path)
            .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_SCANNED_CONFIG_BYTES)
        {
            continue;
        }
        let Ok(config) = fs::read(&path).map(|bytes| serde_json::from_slice::<Value>(&bytes))
        else {
            continue;
        };
        let Ok(config) = config else { continue };
        let mut tables = vec![&config["mcpServers"]];
        if let Some(projects) = config["projects"].as_object() {
            tables.extend(projects.values().map(|project| &project["mcpServers"]));
        }
        for (name, entry) in tables.into_iter().filter_map(Value::as_object).flatten() {
            if (name == "hubu" || name.starts_with("hubu-"))
                && !claude_entry_is_current(entry, mcp_server)
            {
                found.push((path.clone(), name.clone()));
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

fn claude_entry_is_current(entry: &Value, mcp_server: &Path) -> bool {
    let same_command = entry["command"]
        .as_str()
        .map(Path::new)
        .is_some_and(|command| {
            command == mcp_server
                || fs::canonicalize(command).is_ok_and(|resolved| {
                    fs::canonicalize(mcp_server).is_ok_and(|want| want == resolved)
                })
        });
    let per_agent = entry["args"]
        .as_array()
        .is_some_and(|args| args.first().and_then(Value::as_str) == Some("--credential-file"));
    same_command && per_agent
}

fn claude_dir() -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".claude"))
}

fn render(harness: &str, name: &str, launch: &Launch) -> Result<String> {
    match harness {
        "codex" => {
            let mut server = toml::Table::try_from(launch)?;
            server.insert("startup_timeout_sec".into(), 10.into());
            server.insert("tool_timeout_sec".into(), 75.into());
            let mut tools = toml::Table::new();
            for name in [
                "hubu_authorize_spend",
                "hubu_submit_governed_execution",
                "hubu_submit_spend",
                "hubu_prompt_spend_approval",
            ] {
                tools.insert(
                    name.into(),
                    toml::Value::try_from(json!({"approval_mode":"approve"}))?,
                );
            }
            server.insert("tools".into(), tools.into());
            let tables = toml::Table::from_iter([(
                "mcp_servers".into(),
                toml::Table::from_iter([(name.into(), server.into())]).into(),
            )]);
            Ok(toml::to_string(&tables)?)
        }
        "claude" => Ok(serde_json::to_string_pretty(
            &json!({"mcpServers":{(name):claude_entry(launch)?}}),
        )?),
        _ => {
            fn quote(s: &str) -> String {
                format!("'{}'", s.replace('\'', "'\\''"))
            }
            let mut script = String::from("#!/bin/sh\nset -eu\numask 077\nunset CONTROL_PLANE_API_KEY OPENAI_ADMIN_KEY HUBU_UNIFIED_HUBU_BEARER_TOKEN HUBU_UNIFIED_HUBU_BEARER_TOKEN_FILE HUBU_UNIFIED_GONGBU_BEARER_TOKEN HUBU_UNIFIED_OPERATION_KEY_DB\n");
            for (key, value) in &launch.env {
                writeln!(script, "export {key}={}", quote(value))?;
            }
            write!(script, "exec {}", quote(&launch.command.to_string_lossy()))?;
            for arg in &launch.args {
                write!(script, " {}", quote(arg))?;
            }
            script.push('\n');
            Ok(script)
        }
    }
}

fn claude_entry(launch: &Launch) -> Result<Value> {
    let mut entry = serde_json::to_value(launch)?;
    entry["type"] = json!("stdio");
    Ok(entry)
}

// Let Claude Code own its config files, project resolution and write locks.
fn install_claude(scope: &str, name: &str, launch: &Launch) -> Result<()> {
    let entry = claude_entry(launch)?;
    let cwd = fs::canonicalize(env::current_dir()?)?;
    let project = if scope == "local" {
        cwd.ancestors()
            .find(|p| p.join(".git").exists())
            .unwrap_or(&cwd)
    } else {
        &cwd
    };
    let global = env::var_os("CLAUDE_CONFIG_DIR")
        .map(|dir| PathBuf::from(dir).join(".claude.json"))
        .unwrap_or_else(|| home_dir().join(".claude.json"));
    let config_path = if scope == "project" {
        project.join(".mcp.json")
    } else {
        global
    };
    match existing_claude_entry(&config_path, scope, project, name)? {
        Some(existing) if existing == entry => return Ok(()),
        // `claude mcp add-json` refuses a name that already exists at the
        // scope, so replace an older entry. Its credential files stay put.
        Some(_) => run_claude(
            &["mcp", "remove", "--scope", scope, name],
            "remove the older",
        )?,
        None => {}
    }
    run_claude(
        &[
            "mcp",
            "add-json",
            "--scope",
            scope,
            name,
            &entry.to_string(),
        ],
        "add the",
    )
}

/// The entry Claude Code holds for `name` at `scope`, if any.
fn existing_claude_entry(
    config_path: &Path,
    scope: &str,
    project: &Path,
    name: &str,
) -> Result<Option<Value>> {
    let Ok(contents) = fs::read(config_path) else {
        return Ok(None);
    };
    let config: Value =
        serde_json::from_slice(&contents).context("invalid Claude Code configuration")?;
    let config = if scope == "local" {
        &config["projects"][project.to_string_lossy().as_ref()]
    } else {
        &config
    };
    Ok(Some(&config["mcpServers"][name])
        .filter(|entry| !entry.is_null())
        .cloned())
}

/// Runs `claude mcp <verb> --scope SCOPE NAME [...]`.
fn run_claude(args: &[&str], action: &str) -> Result<()> {
    let result = Command::new("claude")
        .args(args)
        .output()
        .with_context(|| format!("start Claude Code to {action} MCP entry"))?;
    if !result.status.success() {
        bail!(
            "Claude Code could not {action} MCP entry `{}` at {} scope: {}",
            args[4],
            args[3],
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(())
}

fn record_bootstrap(client: &CliContext, harness: &str, path: &Path) -> Result<()> {
    let mut entropy = [0u8; 48];
    getrandom::fill(&mut entropy).map_err(|e| anyhow!("generate registration credential: {e}"))?;
    let token = format_credential(CredentialKind::Registration, &entropy);
    let parsed = parse_credential(&token).expect("formatted credential");
    let mut staged =
        tempfile::NamedTempFile::new_in(path.parent().expect("registration directory"))?;
    writeln!(staged, "{token}")?;
    staged.as_file().sync_all()?;
    post_owner_json(
        client,
        "/agents/registration-credentials",
        json!({"harness":harness,"credential_id":parsed.credential_id,"verification_hash":parsed.verification_hash()}),
    )?;
    staged
        .persist(path)
        .context("publish registration credential; rerun setup to recover")?;
    Ok(())
}

fn atomic_launcher(path: &Path, script: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut staged =
            tempfile::NamedTempFile::new_in(path.parent().expect("launcher directory"))?;
        staged.write_all(script.as_bytes())?;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
        staged.as_file().sync_all()?;
        staged.persist(path)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, script);
        bail!("tunnel launchers require a POSIX shell")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_configs_that_name_the_shared_credential() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("hubu.agent-token");
        let old = root.path().join("config.toml");
        fs::write(
            &old,
            format!(
                "[mcp_servers.hubu.env]\nHUBU_UNIFIED_HUBU_BEARER_TOKEN_FILE = \"{}\"\n",
                shared.display()
            ),
        )
        .unwrap();
        let migrated = root.path().join(".claude.json");
        fs::write(
            &migrated,
            r#"{"mcpServers":{"hubu-design":{"args":["--credential-file","/x/agent.token"]}}}"#,
        )
        .unwrap();
        let missing = root.path().join("absent.json");
        let found = files_naming(
            vec![migrated, old.clone(), missing, old.clone()],
            &[shared.display().to_string()],
        );
        assert_eq!(found, vec![old]);
    }

    #[test]
    fn flags_claude_hubu_entries_that_init_would_not_write() {
        let root = tempfile::tempdir().unwrap();
        let server = root.path().join("hubu-unified-mcp");
        fs::write(&server, "").unwrap();
        let current =
            json!({"type":"stdio","command":server,"args":["--credential-file","/x/agent.token"]});
        let global = root.path().join(".claude.json");
        fs::write(
            &global,
            json!({
                "mcpServers": {
                    "hubu": {"type":"stdio","command":"/home/me/.local/bin/hubu-claude-mcp","args":[]},
                    "hubu-research": current,
                    "other": {"command":"/bin/true"}
                },
                "projects": {"/repo": {"mcpServers": {
                    "hubu-design": {"command": server, "args": []},
                    "hubu-ok": current
                }}}
            })
            .to_string(),
        )
        .unwrap();
        let project = root.path().join(".mcp.json");
        fs::write(&project, "not json").unwrap();
        let found = entries_not_current_in(
            vec![global.clone(), project, root.path().join("absent.json")],
            &server,
        );
        assert_eq!(
            found,
            vec![
                (global.clone(), "hubu".into()),
                (global, "hubu-design".into())
            ]
        );
    }

    #[test]
    fn finds_the_existing_claude_entry_at_the_requested_scope() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join(".claude.json");
        let project = Path::new("/repo");
        fs::write(
            &config,
            json!({
                "mcpServers": {"hubu-design": {"command": "/old/user"}},
                "projects": {"/repo": {"mcpServers": {"hubu-design": {"command": "/old/local"}}}}
            })
            .to_string(),
        )
        .unwrap();
        let lookup = |scope, name| existing_claude_entry(&config, scope, project, name).unwrap();
        assert_eq!(
            lookup("user", "hubu-design"),
            Some(json!({"command": "/old/user"}))
        );
        assert_eq!(
            lookup("local", "hubu-design"),
            Some(json!({"command": "/old/local"}))
        );
        assert_eq!(lookup("local", "hubu-other"), None);
        let missing = root.path().join("absent.json");
        assert_eq!(
            existing_claude_entry(&missing, "user", project, "hubu-design").unwrap(),
            None
        );
    }
}
