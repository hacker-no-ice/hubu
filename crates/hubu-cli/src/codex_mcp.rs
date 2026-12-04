use std::{fs, io::Write as _, path::Path};

use anyhow::{anyhow, bail, Context, Result};

const MANAGED_BEGIN: &str = "# >>> hubu managed codex mcp";
const MANAGED_END: &str = "# <<< hubu managed codex mcp";

pub(crate) fn read_config(config_path: &Path) -> Result<String> {
    match fs::read_to_string(config_path) {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("read `{}`", config_path.display())),
    }
}

pub(crate) fn write_role_config(
    config_path: &Path,
    name: &str,
    rendered: &str,
    force: bool,
) -> Result<()> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create Codex config directory `{}`", parent.display()))?;
    }
    let existing = read_config(config_path)?;
    let (begin, end) = markers(name);
    let block = format!("{begin}\n{rendered}{end}\n");
    let updated = upsert(&existing, name, &block, force)?;
    toml::from_str::<toml::Table>(&updated).map_err(|_| {
        anyhow!("updated Codex config is invalid or contains a duplicate MCP entry")
    })?;
    if updated != existing {
        replace_config(config_path, &updated)?;
    }
    const RETIRED_FLAG: &str = "HUBU_MCP_TRUST_CLIENT_APPROVAL";
    let has_flag = |config: &str| {
        config.lines().any(|line| {
            line.split_once('=')
                .is_some_and(|(key, _)| key.trim() == RETIRED_FLAG)
        })
    };
    if has_flag(&existing) && !has_flag(&updated) {
        eprintln!(
            "{RETIRED_FLAG} is retired and ignored. Removed it from the managed Codex config."
        );
    }
    Ok(())
}

fn replace_config(path: &Path, contents: &str) -> Result<()> {
    // Follow an operator-managed symlink and replace its target atomically.
    let path = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(error) => {
            return Err(error).with_context(|| format!("resolve Codex config `{}`", path.display()))
        }
    };
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("stage Codex config `{}`", path.display()))?;
    temporary.write_all(contents.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(&path)
        .with_context(|| format!("replace Codex config `{}`", path.display()))?;
    Ok(())
}

const BEARER_FILE: &str = "HUBU_UNIFIED_HUBU_BEARER_TOKEN_FILE";
const STATE_PATH: &str = "HUBU_UNIFIED_OPERATION_STATE_PATH";
/// Resolve only the default Codex entry belonging to the selected profile.
pub(crate) fn profile_agent_file(
    config: &str,
    endpoint: &str,
    state: &Path,
) -> Result<Option<std::path::PathBuf>> {
    let config = config
        .parse::<toml::Table>()
        .map_err(|_| anyhow!("invalid Codex config TOML"))?;
    let Some(entry) = config
        .get("mcp_servers")
        .and_then(|servers| servers.get("hubu"))
    else {
        return Ok(None);
    };
    let field = |name| entry.get("env")?.get(name)?.as_str();
    if field("HUBU_UNIFIED_HUBU_ENDPOINT") != Some(endpoint)
        || field(STATE_PATH).map(Path::new) != Some(state)
    {
        return Ok(None);
    }
    let args = entry.get("args").and_then(toml::Value::as_array);
    Ok(args
        .and_then(|args| {
            args.windows(2)
                .find(|arg| arg[0].as_str() == Some("--credential-file"))
        })
        .and_then(|arg| arg[1].as_str())
        .map(Into::into))
}

pub(crate) fn profile_config_is_stale(
    path: &Path,
    handoff: &crate::stack::CodexHandoff,
) -> Result<bool> {
    let existing = read_config(path)?;
    let Some((start, end)) = managed_block_range(&existing, "hubu")? else {
        return Ok(false);
    };
    let block = existing
        .lines()
        .skip(start + 1)
        .take(end - start - 1)
        .collect::<Vec<_>>();
    let managed = toml::from_str::<toml::Table>(&join_lines(&block))
        .map_err(|_| anyhow!("the Hubu-managed Codex configuration is invalid TOML"))?;
    let Some(server) = managed
        .get("mcp_servers")
        .and_then(|servers| servers.get("hubu"))
    else {
        return Ok(false);
    };
    if server
        .get("args")
        .and_then(toml::Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .any(|value| value.as_str() == Some("--credential-file"))
        })
    {
        return Ok(false);
    }
    let Some(env) = server.get("env") else {
        return Ok(false);
    };
    let references = |key: &str, path: &Path| {
        env.get(key)
            .and_then(toml::Value::as_str)
            .map(Path::new)
            .is_some_and(|configured| {
                configured == path
                    || fs::canonicalize(configured).is_ok_and(|resolved| {
                        fs::canonicalize(path).is_ok_and(|expected| expected == resolved)
                    })
            })
    };
    let matches_profile = if env.get(STATE_PATH).is_some() {
        references(STATE_PATH, &handoff.operation_state_path)
    } else {
        references(BEARER_FILE, &handoff.hubu_token_file)
            || handoff
                .agent_token_file
                .as_deref()
                .is_some_and(|path| references(BEARER_FILE, path))
    };
    Ok(matches_profile)
}

fn markers(name: &str) -> (String, String) {
    if name == "hubu" {
        return (MANAGED_BEGIN.into(), MANAGED_END.into());
    }
    (
        format!("{MANAGED_BEGIN} {name}"),
        format!("{MANAGED_END} {name}"),
    )
}

fn upsert(existing: &str, name: &str, block: &str, force: bool) -> Result<String> {
    if let Some((start, end)) = managed_block_range(existing, name)? {
        let lines = existing.lines().collect::<Vec<_>>();
        let mut updated = Vec::new();
        updated.extend(lines[..start].iter().copied());
        updated.extend(block.trim_end_matches('\n').lines());
        updated.extend(lines[end + 1..].iter().copied());
        return Ok(join_lines(&updated));
    }

    let table = format!("mcp_servers.{name}");
    let prefix = format!("{table}.");
    let matches = |t: &str| t == table || t.starts_with(&prefix);
    let existing = if contains_table(existing, matches) {
        if !force {
            bail!(
                "Codex config already contains an unmanaged [mcp_servers.{name}] table; pass --force to replace it"
            );
        }
        remove_tables(existing, matches)
    } else {
        existing.to_string()
    };
    Ok(append_block(&existing, block))
}

fn append_block(existing: &str, block: &str) -> String {
    let mut updated = existing.trim_end().to_string();
    if !updated.is_empty() {
        updated.push_str("\n\n");
    }
    updated.push_str(block.trim_end_matches('\n'));
    updated.push('\n');
    updated
}

fn managed_block_range(existing: &str, name: &str) -> Result<Option<(usize, usize)>> {
    let lines = existing.lines().collect::<Vec<_>>();
    let (begin, end_marker) = markers(name);
    let Some(start) = lines.iter().position(|line| line.trim() == begin) else {
        return Ok(None);
    };
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(index, line)| (line.trim() == end_marker).then_some(index))
        .ok_or_else(|| anyhow!("Codex config has a Hubu managed block without an end marker"))?;
    Ok(Some((start, end)))
}

fn join_lines(lines: &[&str]) -> String {
    let mut value = lines.join("\n");
    value.push('\n');
    value
}

fn contains_table(config: &str, matches: impl Fn(&str) -> bool) -> bool {
    config.lines().filter_map(table_name).any(matches)
}

fn remove_tables(config: &str, matches: impl Fn(&str) -> bool) -> String {
    let mut kept = Vec::new();
    let mut skipping = false;
    for line in config.lines() {
        if let Some(table) = table_name(line) {
            skipping = matches(table);
        }
        if !skipping {
            kept.push(line);
        }
    }
    join_lines(&kept)
}

fn table_name(line: &str) -> Option<&str> {
    let trimmed = line
        .split_once('#')
        .map(|(before_comment, _)| before_comment)
        .unwrap_or(line)
        .trim();
    if trimmed.starts_with("[[") || !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    Some(trimmed.trim_start_matches('[').trim_end_matches(']').trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_agent_file_matches_both_profile_endpoint_and_registry() {
        let config = r#"[mcp_servers.hubu]
args = ["--credential-file", "/codex/hubu/user/hubu/agent.token"]
[mcp_servers.hubu.env]
HUBU_UNIFIED_HUBU_ENDPOINT = "http://localhost:8787"
HUBU_UNIFIED_OPERATION_STATE_PATH = "/profile/ops"
"#;
        let state = Path::new("/profile/ops");
        let endpoint = "http://localhost:8787";
        assert_eq!(
            profile_agent_file(config, endpoint, state)
                .unwrap()
                .as_deref(),
            Some(Path::new("/codex/hubu/user/hubu/agent.token"))
        );
        assert!(profile_agent_file(config, "http://localhost:9999", state)
            .unwrap()
            .is_none());
        assert!(
            profile_agent_file(config, endpoint, Path::new("/other/ops"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn detects_only_the_started_profiles_legacy_block() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        let existing = append_block(r#"model = "keep-me""#, &format!(
            "{MANAGED_BEGIN}\n[mcp_servers.hubu]\ncommand = \"old-mcp\"\nenabled = false\nargs = [\"--wrapper\"]\ntool_timeout_sec = 99\n\n[mcp_servers.hubu.env]\n{BEARER_FILE} = \"/profiles/alpha/owner\"\nHUBU_MCP_TRUST_CLIENT_APPROVAL = \"1\"\nHUBU_APPROVAL_TOKEN_FILE = \"/profiles/alpha/retired\"\nHUBU_UNIFIED_OPERATION_KEY_DB = \"/custom/operation-keys.sqlite3\"\n[mcp_servers.hubu.tools.custom]\napproval_mode = \"prompt\"\n{MANAGED_END}\n"));
        fs::write(&config, &existing).unwrap();
        let handoff = |name: &str| {
            serde_json::from_value(serde_json::json!({
                "schema_version": 2,
                "mcp_server": "/new/hubu-unified-mcp",
                "hubu_endpoint": "http://127.0.0.1:8787",
                "hubu_token_file": format!("/profiles/{name}/owner"),
                "agent_token_file": format!("/profiles/{name}/agent"),
                "operation_state_path": format!("/profiles/{name}/operations.sqlite3"),
            }))
            .unwrap()
        };
        assert!(!profile_config_is_stale(&config, &handoff("beta")).unwrap());
        assert!(profile_config_is_stale(&config, &handoff("alpha")).unwrap());
        assert_eq!(read_config(&config).unwrap(), existing);
    }
}
