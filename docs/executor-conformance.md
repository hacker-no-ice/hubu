# Executor Conformance Suite

Hubu publishes a black-box conformance suite for the
[`hubu-spend-executor-v4.5` contract](spend-executor-contract.md). The suite uses isolated
fixtures to exercise Hubu's lifecycle. Managed stacks support Gongbu only.

The suite has four parts.

- [`fixtures/hubu-executor-conformance-v4.5.json`](../fixtures/hubu-executor-conformance-v4.5.json):
  the versioned fixture corpus. It holds the expected v4.5 requests,
  responses, error codes, and retry decisions, including exact sub-cent
  amounts and malformed v4.5 amounts that Hubu must reject.
- [`fixtures/hubu-executor-conformance-v4.4.json`](../fixtures/hubu-executor-conformance-v4.4.json):
  a small legacy variant descriptor for executors that still send whole cents.
  The runner reuses scenarios S01–S12, setup and assertions from the v4.5
  corpus and converts only executor amount encoding and scenario identity
  prefixes. Select it with `--corpus`. A target passes the contract check when its guidance lists the
  corpus version in `supported_protocol_versions`.
- [`scripts/hubu-executor-conformance.py`](../scripts/hubu-executor-conformance.py):
  a runner that needs only the Python standard library. It replays the corpus
  against the public HTTP API of a real `hubu-server`.
- [`scripts/hubu-executor-conformance-reference-plugin.py`](../scripts/hubu-executor-conformance-reference-plugin.py):
  a second fixture that runs in its own process.

CI runs [`scripts/integration-executor-conformance.sh`](../scripts/integration-executor-conformance.sh).
It runs the v4.5 corpus once with the built-in executor side and once through
the bundled reference fixture, then the legacy v4.4 corpus with the built-in side.

## Hubu contract assertions and Gongbu-owned tests

This suite validates the **Hubu control plane** only. It never calls a
provider, stores an artifact, or runs Gongbu recovery logic. Its provider
request IDs, pricing snapshots, and artifact references are deterministic
fixture strings. They prove only that Hubu stores and replays the values an
executor reports.

| Concern | Owner | Where it is tested |
| --- | --- | --- |
| Authorization, holds, claims, leases, settlement, release, reconciliation, ledger postings, budget charges | Hubu | This suite (scenarios S01–S12) |
| Gongbu's mapping of Hubu responses to retry/recovery activity classes | Gongbu | `hubu_conformance_retry_decisions_map_to_gongbu_activity_classes` in [`crates/gongbu-api/src/hubu/mod.rs`](../crates/gongbu-api/src/hubu/mod.rs), driven by the corpus `retry_decisions` table |
| Gongbu workflow against a real Hubu, including dropped claim/settlement responses | Gongbu | [`crates/gongbu-api/tests/hubu_executor_e2e.rs`](../crates/gongbu-api/tests/hubu_executor_e2e.rs) via [`scripts/integration-hubu-gongbu-executor.sh`](../scripts/integration-hubu-gongbu-executor.sh); it starts Hubu with the corpus `server_profile` |
| Live provider calls, provider adapters, artifacts, and provider-side recovery | Gongbu | Gongbu's opt-in live-provider tests ([Gongbu execution](gongbu-execution.md)); never run by ordinary CI |

## Running the suite

Against an isolated, runner-managed server. The runner owns the process, so it
can kill and restart it for fault injection:

```bash
cargo build --locked --bin hubu-server
HUBU_OWNER_PRESENCE_PROVIDER=fixture python3 scripts/hubu-executor-conformance.py --server-bin target/debug/hubu-server
```

The runner generates fresh credentials at startup and on every restart.
It writes Hubu's verifier and signing seed to stdin. Only the executor
fixture uses the matching secret. The owner bearer covers setup and observer
requests. Reconciliation with evidence remains an owner action.

Run `scripts/integration-executor-conformance.sh` to select the scripted owner
presence provider for this isolated test database and exercise both fixtures.
The runner no longer attaches to an existing stack or accepts an arbitrary
executor command.

### Bundled reference fixture

`--reference-plugin` runs the bundled Python fixture over JSON lines.
Each invocation includes the current test executor credential on stdin.
This field stays out of transcripts. The fixture sends
`Authorization: Hubu-Executor <secret>` to the loopback fault proxy.
Probes that reuse that credential for human reconciliation must fail with
`executor_credential_invalid`.

For a dropped-response step, the proxy forwards the request so Hubu
commits it. It then closes the executor's connection without writing a
response. The executor's own HTTP client therefore sees a real transport loss,
and it must answer with `transport_error`. The step fails if the executor
reports an HTTP response it could not have received, or if the request never
reached Hubu. Invoke messages don't say which steps drop the response.

## Corpus format and determinism

- Executor requests are identified only by the `spend_auth_token_id` or
  `claim_id` Hubu issued. The corpus lists the retired v4.3 identity fields in
  `retired_identity_fields`. The runner refuses a corpus where an executor step
  sends them, unless the step is marked `legacy_identity_probe` and expects
  Hubu to reject it. Executor responses are asserted with `absent` to carry no
  `operation_key`. An executor that passes the suite therefore neither needs
  nor ever sees the private operation key.

- `schema` (`hubu-executor-conformance-v1`) versions the corpus format.
  `corpus_version` versions the fixture content. `protocol_version` names the
  Hubu contract under test. Each contract version gets its own corpus file,
  such as `…-v4.5.json`.
- `operations` maps each operation name to its public route and default actor.
- `retry_decisions` names every non-success outcome an executor must handle.
  For each one it records the observable response (`status`, `error_contains`,
  and JSON `match`), the required executor action, and Gongbu's activity class.
  A step that expects a rejection refers to one of these decisions instead of
  repeating the response.
- `definitions` holds deterministic inputs: typed scopes, exact costs, and
  complete frozen pricing snapshots. Operation keys are fixed strings such as
  `conformance:v4.5:s01:op-a`. They are agent-scoped, and the runner
  registers a fresh agent and budget for every scenario.
- Server-generated IDs and timestamps are **never** asserted literally. Steps
  `capture` them and assert them by relation: `same`, `different`, `before`,
  `not_after`, `non_null`.
- Fault injection is part of the fixture:
  - `"fault": "drop_response"` routes the request through the fault proxy.
    Hubu commits the request, but the proxy closes the caller's connection
    before any response, so the caller (including the reference fixture's HTTP
    client) sees only an ambiguous outcome.
  - `{"control": "restart_hubu"}` SIGKILLs and restarts `hubu-server` on the
    same database.
  - `{"control": "await_reconciliation_required"}` polls the public claim until
    Hubu itself reports lease expiry. The `conformance_short` lease profile
    (1-second claim TTL) makes this fast without an injected clock.

## Scenario map

| Scenario | Corpus ID | Key black-box assertions |
| --- | --- | --- |
| 1. Two independent provider operations under one agent budget | `S01` | Two allowed authorizations against the **same** budget produce distinct tokens, holds, decisions, and claims. Budget frozen 700 / remaining 300. Two claimed authorization records share a task reference. No postings while claimed. |
| 2. Settle both with precise costs and immutable references | `S02` (includes `S01`) | Exact costs `3.500001` and `2.5001` USD charge 351 and 251 cents with 49-cent releases each. Snapshots, provider request IDs, and artifact references are returned unchanged. Changed provider reference, artifact reference, or an equal-but-rescaled cost is rejected. Exactly one `external_provider` posting per settlement, linked to its claim and authorization record. Budget coverage has no unaccounted consumption. |
| 3. Ambiguous retry of authorization, claim, and finalization | `S03` | Each stage's first response is dropped. Retries return the same token, hold, claim, and settlement (`idempotent_replay`, same timestamps). One hold, one consumption, one posting, one authorization record. |
| 4. Operation-key reuse with changed scope | `S04` | Changed amount, provider scope, or lease profile returns `409 create_new_operation`. Claims with a changed amount or scope are rejected, and a claim carrying the retired v4.3 `operation_key` is rejected. No extra hold. Exact replay still recovers the original. Changed scope is still rejected after claim. |
| 5. Release before billable work | `S05` | The claim response is lost; the retired `agent_id` + `operation_key` release is rejected, then replaying the identical claim recovers the `claim_id` and the executor releases by it. Release returns the full hold once (replay by `claim_id` keeps `finalized_at`). Settlement after release is rejected. Claim replay reports `released`. No posting, no receipt. |
| 6. Settlement response loss | `S06` | The claim shows `settled` after the lost response. A release named by the token instead of the `claim_id` is rejected. Release cannot erase billed work. The identical retry returns the stored settlement. A changed-cost retry is rejected. One consumption and one posting. |
| 7. Lease expiry into reconciliation | `S07` | Hubu marks the expired claim `reconciliation_required` and keeps the hold `claimed`/frozen. Normal settle and release are rejected. The claim appears in the owner reconciliation queue. The authorization record shows `reconciliation_required`. No posting. |
| 8. Human reconciliation, both outcomes | `S08` | Executor attempts with only the executor credential or that same value presented as a human capability are rejected for both outcomes, and the queue is unchanged. The human `vendor_billed` path settles with one posting. `vendor_did_not_bill` releases with no posting. Replays are stable. Changed evidence is rejected. |
| 9. Restart between stages | `S09` | SIGKILL/restart after authorization (including a denied-then-corrected revision), after claim, and after a lost settlement response. Every replay returns the same durable IDs and timestamps. Budget and posting stay consistent. |
| 10. Operation maximum and agent budget | `S10` | Authorization over the budget, over the remaining balance, and one cent past exhaustion is denied with no hold. A claim above the operation maximum is rejected. Settlement one cent over the maximum is rejected and leaves the hold claimed. Settlement at exactly the maximum succeeds. A denied key can be corrected within the remaining balance. |

Scenarios `S11` and `S12` cover the router's operation-bound admission void:
wrong private operation keys are rejected; a void returns the full hold with no
ledger posting, replays after restart, and prevents a later claim; a claim that
wins first prevents void. Router steps use the normal backend bearer plus the
private operation key and bound account. They bypass the executor plugin,
which continues to use token-only claims and claim-only finalization.

The former scenario 11 (executor capability cannot call administrative routes)
belongs to HUB-32. Add it to this corpus when an executor-scoped credential
exists.

S09's corrected-retry restart step is a regression guard. Hubu previously
recreated a superseded `(agent_id, operation_key)` unique index on every
database open. After a denied authorization was corrected under the same
operation key, `hubu-server` then refused to restart.
