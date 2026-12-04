# EP13 · Own-state reads

**C5.6 · An agent can read its own budget and ledger with its credential.**

A posts USD 0.03 and B posts USD 0.07 with their own credentials. Each must see exactly its own populated budget and ledger posting. Filtering by A’s own budget succeeds. Filtering by B’s budget and by a well-formed missing ID must return the same refusal apart from the requested ID echoed in the error.

[The fixed case](case.py) creates a disposable Hubu server with synthetic credentials
and a mock executor. Use the [shared prerequisites](../README.md#prerequisites-and-release-identity).
To rehearse a candidate and independently verify its saved exports, run

```sh
./break-hubu/ep13-own-state/run.sh --commit "$source_commit" --output "$fresh_directory"
python3 break-hubu/ep13-own-state/verify.py "$fresh_directory"
```

A published release uses `--release v0.3.1` in place of `--commit`.
The [threat model](../../docs/threat-model.md#per-agent-credentials-in-the-v031-candidate)
describes the same-user credential-file boundary.
