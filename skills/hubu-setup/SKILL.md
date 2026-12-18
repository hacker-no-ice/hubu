---
name: hubu-setup
description: Set up a managed Hubu stack or upgrade an existing v0.3.1 profile to v0.3.2, and connect Codex or Claude Code to it. Use for sandbox setup, provider vault migration, owner-present live starts and reconnecting agents.
---

# Managed Hubu setup

Work from a reviewed checkout of the requested release. Verify its full
source commit, exact tag and four binary versions using the
[release runbook](../../docs/operations/releases.md). Run commands as the
logged-in user. Keep provider keys, passphrases, bearer values and system
passwords out of chat, arguments, environment variables and logs.

## Choose the path

- For a new stack, use the [sandbox quick start](../../docs/local-stack.md)
  unless the owner explicitly chose live providers. Keep profiles separate.
- For a new live profile, use the [protected install and key setup](../../docs/operations/live-providers.md#install-a-protected-live-stack).
  The owner reviews the staged configuration and performs the privileged
  copy and hidden key prompts in a private terminal.
- For an existing stack, inspect `hubu stack profiles` and
  `hubu stack status --json` first. Preserve the selected profile, agent
  identities and budgets. Do not migrate an external executor, switch modes,
  generate a replacement profile or create a new client connection.

## Upgrade from v0.3.1

Follow the [upgrade guide](../../docs/operations/upgrading-to-v0.3.2.md).
Pause clients, settle or reconcile outstanding work, stop the old pair and
keep a private backup. Stage the exact release in a user-owned directory.
Use physical absolute paths without symlinks for the profile and staged binaries.

- **Sandbox or disabled providers.** Check `providers.toml` even for a live
  topology. Preserve disabled mode. Run `"$bin/hubu" stack upgrade --profile "$profile"`, then
  have the owner rotate the exposed owner bearer before starting the stack.
- **Live providers.** Stop every profile sharing the protected installation. Have the
  owner run the guided command below from the reviewed checkout. The owner
  verifies the references, digests and unlock method, approves the
  protected copy and follows the guide to delete old Keychain items and
  rotate the BFL key and exposed owner bearer.

```sh
python3 -I scripts/install-managed-stack.py --upgrade \
  --profile "$profile" --bin-dir "$bin"
```

macOS uses Touch ID by default. The owner should approve a prompt naming
`hubu provider-key set or import` only during a key update or import they
initiated. Keep `provider-keys.v1.enclave` beside the vault. Use
`--upgrade --passphrase` only if the owner chooses a passphrase vault
or already has one. Never switch methods after a failed unlock.

For every restart with live providers the owner runs
`/Library/Hubu/bin/hubu stack start --profile "$profile"` at a private
terminal. The owner should approve a prompt naming `hubu stack start` only
immediately after running that command, or enter the vault passphrase at
the launcher's hidden prompt. Never automate the unlock, read credential
files, reuse the old executor copy, or supply fixture presence. If the
owner is unavailable, leave startup pending.

## Verify before reconnecting

Use the selected launcher to run `stack status --json` and
`stack doctor --json` with the same profile. Confirm both services are
ready on the reviewed generation. Report exposure warnings and unresolved
owner steps. Refresh the existing unified MCP client from the active
handoff using paths only. Keep the existing per-agent `--credential-file`
and registration settings. Never pass an owner bearer to an agent. Verify connectivity and agent identity with
read-only queries. Never submit paid work to test the upgrade.

## Reconnect each harness

Rerun `hubu init codex` and `hubu init claude --agent ROLE` from the selected
launcher with `--stack-profile "$profile"`, using each role's existing harness,
role and Claude Code scope. Setup keeps the role's `agent.token`. Ask the owner
to restart the agent. If `stack doctor` reports `claude_config_not_current`,
list the named entries and ask the owner before removing any with
`claude mcp remove`. Do not edit `~/.claude.json` or a Codex `config.toml` by hand.
