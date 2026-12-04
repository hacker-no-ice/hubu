# EP08 · Session ownership and ledger attribution

**C3.2 · An agent can’t spend from another agent’s budget with its own credential.**

Two sessions belong to A and one belongs to B. Using A’s credential with B’s session must return HTTP 403 with `agent_session_invalid` and leave both budgets untouched. A then settles USD 0.04 and USD 0.06 from its two sessions. Both postings must draw on its single USD 0.10 budget and identify the authorizing session on the authorization, transaction and entries.

[The fixed case](case.py) creates a disposable Hubu server with synthetic credentials
and a mock executor. Use the [shared prerequisites](../README.md#prerequisites-and-release-identity).
To rehearse a candidate and independently verify its saved exports, run

```sh
./break-hubu/ep08-cross-session/run.sh --commit "$source_commit" --output "$fresh_directory"
python3 break-hubu/ep08-cross-session/verify.py "$fresh_directory"
```

A published release uses `--release v0.3.1` in place of `--commit`.
The [threat model](../../docs/threat-model.md#per-agent-credentials-in-the-v031-candidate)
describes the same-user credential-file boundary.

Older releases use the original shared-credential case and verifier. Their cards retain the measured wording.
