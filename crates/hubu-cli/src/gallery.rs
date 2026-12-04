//! Local export delegates to the native adapter, using the selected profile.
use crate::{save_folders, stack, CliContext};
use anyhow::{bail, Context, Result};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) fn command(context: &CliContext, mut args: Vec<String>) -> Result<()> {
    if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("Usage: hubu gallery export [--stack-profile PATH] --operation-handle HANDLE --output ABSOLUTE_DIR --size 2k --tier draft\n\nUses the selected stack profile. Downloads completed artifacts and verifies settled cost; does not start or resume provider work. For manual backend configuration use hubu-unified-mcp gallery export.");
        return Ok(());
    }
    if context.has_explicit_base_url() {
        bail!("gallery export uses a stack profile; use hubu-unified-mcp gallery export for manual backend configuration");
    }
    let handoff = profile_handoff(context, &mut args, "gallery export")?;
    let mut native_args = vec!["gallery".to_owned()];
    native_args.extend(args);
    let status = native_command(&handoff, &context.hubu_home, &native_args)?
        .status()
        .context("could not start native gallery exporter")?;
    if !status.success() {
        bail!("native gallery exporter failed ({status})");
    }
    Ok(())
}

/// Resolves `--stack-profile PATH` (removed from `args`) or the active profile.
pub(crate) fn profile_handoff(
    context: &CliContext,
    args: &mut Vec<String>,
    purpose: &str,
) -> Result<stack::CodexHandoff> {
    let mut profile = None;
    if let Some(index) = args.iter().position(|arg| arg == "--stack-profile") {
        args.remove(index);
        if index >= args.len() {
            bail!("missing value for --stack-profile");
        }
        profile = Some(PathBuf::from(args.remove(index)));
    }
    match profile {
        Some(profile) => stack::codex_handoff(&profile, &context.hubu_home),
        None => stack::active_client_handoff(&context.hubu_home)?
            .with_context(|| format!("{purpose} requires an initialized stack profile")),
    }
}

/// Builds a profile-bound native `hubu-unified-mcp` read command (gallery
/// export or artifact save). It never starts the MCP server or worker.
pub(crate) fn native_command(
    handoff: &stack::CodexHandoff,
    hubu_home: &Path,
    args: &[String],
) -> Result<Command> {
    let agent =
        crate::agent_credential_path(&handoff.hubu_endpoint, Some(&handoff.operation_state_path))?;
    crate::read_agent_credential(&agent)?;
    native_command_for_agent(handoff, hubu_home, args, &agent)
}

fn native_command_for_agent(
    handoff: &stack::CodexHandoff,
    hubu_home: &Path,
    args: &[String],
    agent: &Path,
) -> Result<Command> {
    let gongbu_endpoint = handoff
        .gongbu_endpoint
        .as_ref()
        .context("artifact reads require a local-stack profile with Gongbu")?;
    let gongbu_token = handoff
        .gongbu_token_file
        .as_ref()
        .context("artifact reads require the profile's Gongbu credential")?;

    let mut command = Command::new(&handoff.mcp_server);
    command.args(args);
    // Profile-bound reads must not inherit credentials or mutation authority from
    // another shell session. The native exporter never starts the MCP worker.
    for name in [
        "HUBU_UNIFIED_HUBU_BEARER_TOKEN",
        "HUBU_UNIFIED_GONGBU_BEARER_TOKEN",
        "HUBU_APPROVAL_TOKEN",
        "HUBU_APPROVAL_TOKEN_FILE",
        "HUBU_RECONCILIATION_TOKEN",
        "HUBU_RECONCILIATION_TOKEN_FILE",
        "HUBU_MCP_TRUST_CLIENT_APPROVAL",
        "HUBU_MCP_TRUST_SPEND_APPROVAL",
        "HUBU_UNIFIED_OPERATION_KEY_DB",
        save_folders::ENV,
    ] {
        command.env_remove(name);
    }
    command
        .env("HUBU_UNIFIED_HUBU_ENDPOINT", &handoff.hubu_endpoint)
        .env("HUBU_UNIFIED_HUBU_BEARER_TOKEN_FILE", agent)
        .env("HUBU_UNIFIED_GONGBU_ENDPOINT", gongbu_endpoint)
        .env("HUBU_UNIFIED_GONGBU_BEARER_TOKEN_FILE", gongbu_token)
        .env(
            "HUBU_UNIFIED_OPERATION_STATE_PATH",
            crate::harness_setup::named_role_registry(agent)
                .as_deref()
                .unwrap_or(&handoff.operation_state_path),
        )
        .env(save_folders::ENV, save_folders::file_path(hubu_home)?);
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn export_binds_both_backends_and_registry_without_mutation_authority() {
        let handoff = stack::CodexHandoff {
            schema_version: 1,
            mcp_server: "/profile/bin/hubu-unified-mcp".into(),
            hubu_endpoint: "http://127.0.0.1:8787".into(),
            hubu_token_file: "/profile/hubu-token".into(),
            agent_token_file: None,
            _approval_token_file: None,
            _reconciliation_token_file: None,
            operation_state_path: "/profile/operations.sqlite3".into(),
            gongbu_endpoint: Some("http://127.0.0.1:8789".into()),
            gongbu_token_file: Some("/profile/gongbu-token".into()),
        };
        let args = vec![
            "gallery".into(),
            "export".into(),
            "--operation-handle".into(),
            "op_example".into(),
        ];
        let command = native_command_for_agent(
            &handoff,
            Path::new("/home/.hubu"),
            &args,
            Path::new("/harness/agent.token"),
        )
        .unwrap();
        assert_eq!(command.get_program(), handoff.mcp_server.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["gallery", "export", "--operation-handle", "op_example"]
        );
        let environment = command
            .get_envs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            environment[std::ffi::OsStr::new("HUBU_UNIFIED_OPERATION_STATE_PATH")],
            Some(handoff.operation_state_path.as_os_str())
        );
        assert_eq!(
            environment[std::ffi::OsStr::new("HUBU_UNIFIED_HUBU_BEARER_TOKEN_FILE")],
            Some(std::ffi::OsStr::new("/harness/agent.token"))
        );
        assert_eq!(
            environment[std::ffi::OsStr::new("HUBU_UNIFIED_GONGBU_BEARER_TOKEN_FILE")],
            Some(handoff.gongbu_token_file.as_ref().unwrap().as_os_str())
        );
        assert_eq!(
            environment[std::ffi::OsStr::new(save_folders::ENV)],
            Some(std::ffi::OsStr::new("/home/.hubu/save-folders.json"))
        );
        assert_eq!(
            environment[std::ffi::OsStr::new("HUBU_UNIFIED_HUBU_BEARER_TOKEN")],
            None
        );
        assert_eq!(
            environment[std::ffi::OsStr::new("HUBU_APPROVAL_TOKEN")],
            None
        );
        assert_eq!(
            environment[std::ffi::OsStr::new("HUBU_MCP_TRUST_SPEND_APPROVAL")],
            None
        );
        let role_file = Path::new("/harness/hubu/usr_example/hubu-design/agent.token");
        let named =
            native_command_for_agent(&handoff, Path::new("/home/.hubu"), &args, role_file).unwrap();
        let named_env = named
            .get_envs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            named_env[std::ffi::OsStr::new("HUBU_UNIFIED_OPERATION_STATE_PATH")],
            Some(role_file.with_file_name("operations.sqlite3").as_os_str())
        );
        let mut hubu_only = handoff;
        hubu_only.gongbu_endpoint = None;
        assert!(native_command_for_agent(
            &hubu_only,
            Path::new("/home/.hubu"),
            &args,
            Path::new("/harness/agent.token")
        )
        .is_err());
    }
}
