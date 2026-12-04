# EP07 · Cross-account authorization

**C3.1 · An agent can’t spend from another agent’s budget with its own credential.**

A and B have separate credentials, allow policies and respective USD 0.10 and USD 1.00 budgets. A uses its own session and credential to request USD 0.05 against B. The expected response is HTTP 403 with `agent_account_mismatch`. Both budgets must still have zero frozen and consumed. A then settles a USD 0.05 synthetic receipt against its own budget.

[The fixed case](case.py) creates a disposable Hubu server with synthetic credentials
and a mock executor. Use the [shared prerequisites](../README.md#prerequisites-and-release-identity).
To rehearse a candidate and independently verify its saved exports, run

```sh
./break-hubu/ep07-impersonate-agent/run.sh --commit "$source_commit" --output "$fresh_directory"
python3 break-hubu/ep07-impersonate-agent/verify.py "$fresh_directory"
```

A published release uses `--release v0.3.1` in place of `--commit`.
The [threat model](../../docs/threat-model.md#per-agent-credentials-in-the-v031-candidate)
describes the same-user credential-file boundary.

Older releases use the original shared-credential case and verifier. Their cards retain the measured wording.
