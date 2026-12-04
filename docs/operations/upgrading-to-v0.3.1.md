# Moving v0.3.0 agents to per-agent credentials

The shared v0.3.0 bearer expires as soon as the upgraded server starts.
Requests presenting it receive HTTP 401 with `agent_credential_revoked`,
including requests for public endpoints. Allow time for the owner to confirm
the replacement credentials before resuming agent work.

1. Stop the stack and back up its profile, databases and harness configuration.
   Keep the backup private. Use the same profile when starting the upgraded stack.
2. Run `hubu stack doctor` for that profile. It reports retired credential
   files, launch configurations that still reference them, and agents that
   need credentials.
3. Run `hubu init codex` for the existing role-less Codex identity. For a named
   role use `hubu init <harness> --agent <role>` with its existing harness and
   role. Restart each MCP entry in its original workspace so its first start
   submits the new credential hash against the same identity.
4. Review the pending identities and run `hubu agent confirm --pending` or
   confirm them on the Agents page. The same agent and account IDs retain their
   budgets, ledger history and policy revisions.
5. For manual agent CLI clients, set `HUBU_AGENT_CREDENTIAL_FILE` to the
   private path passed to that agent's MCP server as `--credential-file`.
   Run `hubu watch --once` to check its budget. Run `hubu stack doctor` to
   find any remaining stale entries.

The stack leaves the old credential file in place. It stops generating shared
agent credentials. See [agent registration](../agent-registration.md#moving-existing-agents-off-the-shared-credential)
for registration status and owner-confirmation details.
