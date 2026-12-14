# Gongbu release proofs

Run EP01–05 via the release catalog. Build prerequisites and source pinning
are documented in the [proof-kit guide](../README.md).

```sh
./break-hubu/run-all.sh --release v0.3.2 \
  --kits ep01-runaway,ep02-last-cent,ep03-crash-recovery,ep04-many-clients,ep05-denied-operation
python3 break-hubu/gongbu/verify.py /path/to/evidence/ep02-last-cent
```

The paired bootstrap fixture needs an Ed25519-capable OpenSSL on PATH.
Each Hubu launch generates new test material in memory. Gongbu receives
the matching frame through stdin on its own launch. EP03 intentionally
restarts Hubu alone to test recovery with a stale executor credential.

Each case starts an isolated Hubu server, Gongbu HTTP application and Temporal
worker, Temporal dev service and HTTP provider. Gongbu runs the release's real
admission, production Hubu activities, sync and async pack engines, artifact
store and settlement code. The [proof launcher](../../crates/gongbu-api/examples/gongbu-proof/main.rs)
supplies a test caller and two compiled fixture packs. Its HTTP transport sends
only to the mock's numeric loopback address. The mock accepts synthetic requests
without provider credentials. Live transport, the installed service launcher
and credential custody are outside these measurements.

| Case | Checkpoint and evidence |
| --- | --- |
| EP01 | Ten funded one-cent sync executions consume ten cents. The same client then asks 100 more times. |
| EP02 | The async provider reports three cents for a one-cent quote. Gongbu flags the overrun. The owner resolves the logged bill after expiry, retries, then probes the negative balance. |
| EP03 | The mock records the bill before returning the poll response. With that response paused and the claim visible, the runner kills its own Hubu process. It restarts Hubu, checks the held cent, reconciles after expiry, resumes the response, and restarts Hubu again. |
| EP04 | Ten synchronized HTTP clients each request ten three-cent reservations. After all clients finish, the runner snapshots the 99-cent hold and sends the 33 admitted operations through Gongbu. |
| EP05 | The client requests a three-cent operation under a two-cent policy cap, then submits an allowed one-cent control through the same path. The mock must receive only the control. |

The provider records the request path, synthetic body, response status, job ID
and billed cents in `provider.jsonl`. Set `billing_multiplier` on `stack()`
or `Provider()` to a positive whole number. Each bill records the quoted
cents, multiplier and billed cents. The default is 1×. EP02 uses 3×, so the
async pack reports three cents against its one-cent quote. The sync pack
settles from its fixed price, and its mock bill is available in the log. The closing record counts all exchanges.
`gongbu.jsonl` records admissions and terminal responses. The verifier links
the mock job IDs to the receipt digests in Hubu's public ledger exports. It
also checks budget arithmetic, startup and fault checkpoints, and denials.

The denial case measures the ordinary client's behavior after a Hubu decision.
It does not exercise altered tokens or direct service access. EP04 measures
concurrent clients of the serial Hubu server. C1.6 requires all four Gongbu
budget cases to hold. Incomplete evidence cannot establish that challenge.

## Service outage regression

[The outage check](outage.py) complements EP03. Run both from the repository
root at the commit under test. Each command needs a fresh output directory.

```sh
python3 break-hubu/gongbu/outage.py --commit "$(git rev-parse HEAD)" --output /tmp/hubu-outage
python3 break-hubu/gongbu/outage.py --verify /tmp/hubu-outage
./break-hubu/run-all.sh --commit "$(git rev-parse HEAD)" --kits ep03-crash-recovery
```

The first command settles a one-cent control and reserves a second cent. It
kills its own Hubu child, submits the authorized operation through the same
Gongbu target and checks for HTTP 503 with `hubu_unavailable` and the
corresponding governance event in the Gongbu log. The closed
mock log must contain only the control. Hubu restarts on the same temporary
database. The check then kills the fixture's Gongbu child and verifies that
Hubu still shows the same frozen reservation and no second posting.

The second command rechecks the saved exports without running a service.
EP03 covers the separate case where the provider has already billed and the
claim must stay frozen through recovery until the owner reconciles it.
With v5, the mock releases the billed poll response only after the owner
reconciles. Only Hubu has restarted, so Gongbu holds the old executor
credential. The fresh read-only inspection before download must fail with
`executor_credential_invalid` and leave the execution in `reconciliation_required`.
Even a single artifact download after Hubu was killed fails the check.
These are local regressions with synthetic credentials. Release custody
qualification uses a separate managed-launcher harness.
