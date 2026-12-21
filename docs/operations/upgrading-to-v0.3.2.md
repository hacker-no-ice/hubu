# Upgrade a managed stack from v0.3.1 to v0.3.2

The owner needs to be at the Mac for the migration and each start with live providers.
Schedule downtime for the whole stack. The four binaries move together
to executor contract v5. Only the first-party Gongbu executor is supported.
If you use a custom executor or external service, stop here and review the
topology before upgrading.

v0.3.2 supports Apple silicon Macs only. Stay on v0.3.1 on an Intel Mac.

Wait for a qualified release before moving a working profile.
The [setup skill](../../skills/hubu-setup/SKILL.md)
covers agent-assisted verification. Only the owner should enter keys, a
passphrase or a system password in a private terminal. Keep those values
out of chat, command lines and environment variables.

## Prepare the profile

1. Use `hubu stack profiles` and `hubu stack status --json` to confirm the
   current profile, installed binaries and generation. Record their versions
   and source commits. Use the physical absolute profile path without
   symlinks. Check it with `pwd -P` in the profile directory.
2. Pause clients. Finish submitted work, reconcile uncertain charges and
   account for outstanding holds before the cutover. Never resubmit a job
   to find out whether the provider accepted it.
3. Stop the old pair with its original launcher. Confirm both services are
   stopped. Back up the profile and any separate databases, artifacts and
   client settings privately. Old backups can contain readable credentials.
4. Follow the [exact source installation instructions](releases.md#install-an-exact-release-from-source-macos)
   for the published tag and full commit. Stage the four binaries under a
   separate user-owned prefix. Check each `--version` against that commit.
   Run the following steps from the same reviewed checkout.

```sh
profile=/absolute/path/to/existing-profile
bin=/absolute/path/to/staged/bin
```

## Upgrade with sandbox or disabled providers

Use this path when `providers.toml` sets `mode = "sandbox"` or
`mode = "disabled"`, even if `stack.toml` sets `mode = "live"`. The
upgrade preserves both settings. Never enable spending to migrate.
No vault, Keychain import or protected installation is needed. Keep this
binary directory available. The profile will use it on subsequent starts.
After the upgrade, rotate the owner bearer as described below while
the stack is still stopped.

```sh
"$bin/hubu" stack upgrade --profile "$profile"
# Rotate the old owner bearer before restarting.
"$bin/hubu" stack start --profile "$profile"
"$bin/hubu" stack status --json --profile "$profile"
```

Verify both components are ready and the old executor file is gone.

## Migrate a profile with live providers

Check the provider aliases in `credentials.toml`. Each provider's service and
account must match its existing macOS Keychain item. Keep those coordinates
stable so the vault can resolve the same references. Remove any obsolete
`[opaque.gongbu_hubu]` override before proceeding. A managed live profile
requires the standard Gongbu caller file. Stop other live profiles sharing
the installation before changing the binaries.

The installer uses Touch ID by default on macOS. It binds the vault to
this Mac and the current set of enrolled fingerprints. Changing that set
can lock you out. There is no automatic fallback to a password or passphrase.
To create a passphrase vault instead, or to resume with an existing one,
use `--upgrade --passphrase` in the command below. Enter a strong, unique
passphrase only at the hidden prompts.

Run the guided command as the logged-in owner. Compare the four SHA-256
hashes with the reviewed staging binaries and check the unlock method.
Type `upgrade` only when they match. The command uses the same one-time
import as `hubu provider-key import`. Review the service and account pairs.
Approve a Touch ID prompt naming `hubu provider-key set or import` only
during a key update or import you initiated, including this migration.

```sh
shasum -a 256 "$bin/hubu" "$bin/hubu-server" "$bin/hubu-unified-mcp" "$bin/gongbu-server"
python3 -I scripts/install-managed-stack.py --upgrade \
  --profile "$profile" --bin-dir "$bin"
```

The upgrade stages the protected binary paths in `stack.toml`, saves the
encrypted vault at `state/vault/provider-keys.v1` and removes the retired
`state/credentials/gongbu/hubu-executor` copy. In Touch ID mode, keep the
opaque Secure Enclave blob `provider-keys.v1.enclave` beside the vault.
Back up both files together. A backup cannot unlock the vault on another Mac.

Before approving installation, review the staged generation, destinations,
prices, spend limit and displayed digests. Type the generation ID only if
they match. The installer uses sudo
once to place the four binaries and reviewed generation under `/Library/Hubu`.
Do not run the whole migration with sudo.

If interrupted, keep the stack stopped and the old Keychain items intact.
Resolve the error and repeat the same command with the same unlock method.
If a vault already exists, the upgrade unlocks it and checks every configured
reference without reimporting. Use `provider-key set` to fill missing entries before
retrying. Never delete the vault to retry an import.

## Retire old copies and rotate credentials

- **Keychain.** After a successful import, match the service and account
  pairs listed by the command in Keychain Access. Delete only the matching
  old provider items. Import leaves them in place for the owner to verify.
- **BFL and other exposed provider keys.** A process running as your user
  could previously read the BFL key. Create a replacement at the provider,
  update its existing alias at the hidden prompt and revoke the old key.
  Use the same process for any other key that was readable. Remove plaintext
  copies from shell startup files, environment variables and provider CLI
  settings. Keep provider keys out of `credentials.toml`.
- **Hubu owner bearer.** The old executor file contained a copy. Deleting
  that file leaves other copies valid. With the stack stopped, rotate the
  owner bearer too. For a default managed profile with no `files.hubu_auth`
  override, verify `state/credentials/hubu/auth` is the generated regular
  file in this profile. The owner can remove that file so Hubu creates a
  fresh bearer at the next start. For an explicit file, follow the
  [file rotation procedure](../configuration/local-stack/v1/credentials-toml.md)
  and stage the changed configuration again if the path changes. Refresh
  clients that use the old value. Preserve per-agent credentials and the
  Gongbu caller file.

```sh
launcher=/Library/Hubu/bin/hubu
# Use the alias from this profile when replacing the BFL key.
"$launcher" provider-key set bfl_flux2_pro --profile "$profile"
"$launcher" doctor --profile "$profile"
```

Review every exposure warning. Doctor can report likely leftover copies and
previous exposure. It cannot prove all copies are gone.

## Restart and verify

```sh
"$launcher" stack start --profile "$profile"
"$launcher" stack status --json --profile "$profile"
"$launcher" stack doctor --json --profile "$profile"
```

Approve a Touch ID prompt naming `hubu stack start` only immediately after
you run that command. Decline unexpected prompts, even if they name Hubu.
For a passphrase vault, enter the passphrase only at the launcher's hidden prompt.
Gongbu unlocks the vault on each live start. Verify
both components are ready on the reviewed generation. Confirm the retired
`state/credentials/gongbu/hubu-executor` file remains absent. Reconnect
existing clients using the active handoff for endpoints and the Gongbu
caller. Preserve each [agent credential](../unified-mcp.md) and registration
settings. Never give an agent the owner's bearer. Confirm agent identities,
budgets and history with read-only operations.

## Reconnect Codex and Claude Code

The upgrade moves `hubu-unified-mcp` to `/Library/Hubu/bin`. Rerun setup for
each existing role so its entry starts the new binary. Setup replaces an
older entry of the same name and scope, and keeps the role's `agent.token`, so
the agent keeps its identity and budget. Restart the agent afterwards.

```sh
"$launcher" init codex --stack-profile "$profile"
"$launcher" init claude --agent ROLE --stack-profile "$profile"
```

Use the same harness, role and Claude Code scope as before. `"$launcher" stack
doctor` warns with `claude_config_not_current` about a Claude Code `hubu` or
`hubu-<role>` entry that runs another command or has no `--credential-file`,
such as a hand-written wrapper or an older release's binary. An entry under
another name, such as a hand-written `hubu`, is not replaced: remove it with
`claude mcp remove NAME --scope SCOPE` once the new one works.
Codex entries are checked by `codex_config_stale`.

A role you add for the first time needs your confirmation, a budget and a
policy before it can spend. With neither its own policy nor your default one,
every request is refused.
Owner commands read the Codex credential by default. If you use only Claude
Code, name the role's credential instead:

```sh
export HUBU_AGENT_CREDENTIAL_FILE="$HOME/.claude/hubu/USER_ID/hubu-ROLE/agent.token"
"$launcher" agent confirm --pending
"$launcher" budget create --agent-id AGENT_ID --amount 1
"$launcher" policy apply --path POLICY.yaml --agent-id AGENT_ID
```

If startup fails, stop the pair and review the [live stack instructions](live-providers.md#install-a-protected-live-stack).
Check the generation, launcher path and vault references. Keep the vault
intact. Do not restore an old executor token or copy keys into configuration.
For a rollback, restore the matching pre-upgrade binaries and stopped backup
together, with current credentials. Never run an older binary against
upgraded state or restore a revoked key.
