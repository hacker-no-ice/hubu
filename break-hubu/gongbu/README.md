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

## Managed custody harness (HUB-418)

[The harness](custody.py) exercises the real `hubu stack start` on a disposable
GitHub-hosted Mac. The [Gongbu proof build](../../crates/gongbu-api/src/server/proof.rs)
makes two substitutions after normal validation of the installed generation.

| Surface | Proof behavior |
| --- | --- |
| Pack catalog | Replace the staged FLUX target with [the inline mock pack](sync.toml), preserving its synthetic vault reference and using the pack's fixed prices. |
| Provider transport | Send the pack's key header and request to `http://127.0.0.1:47183/v1beta/interactions` only. Ignore proxies, refuse redirects and downloads, and reject any other target, credential format or header before sending. |

A standalone, short-lived Hubu with scripted owner presence creates an agent,
local-only policy and ten-cent budget via public APIs. The harness stops it
and backs up its synthetic database into the offline profile. The managed
pair starts with fresh bootstrap material and ordinary owner presence. The
harness enters new random test inputs through private terminal prompts.
The [mock](mock_provider.py) checks a digest of the vault key in memory.
It must bill one cent for an authorized, settled control before the same-user
shell runs. The default shell checks access to the profile and submits an
incorrect key, which must return HTTP 401. This smoke check makes no
C1.7 or C4 claim.

### Local staging check

Run from the workspace root on macOS with Temporal CLI and protoc on PATH.
Keep the proof binaries separate from any regular build or installation.

```sh
export HUBU_PRODUCT_VERSION=0.3.2-proof GONGBU_PRODUCT_VERSION=0.3.2-proof
export HUBU_SOURCE_COMMIT="$(git rev-parse HEAD)" GONGBU_SOURCE_COMMIT="$(git rev-parse HEAD)"
export GONGBU_BUILD_ID=custody CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked --target-dir target/custody --features gongbu-api/proof \
  --bin hubu --bin hubu-server --bin hubu-unified-mcp --bin gongbu-server
python3 -I break-hubu/gongbu/test_custody.py
python3 -I break-hubu/gongbu/custody.py --bin-dir target/custody/debug --check
```

The check signs private copies, stages the live profile, verifies the
installer plan, tests vault prompts and launcher refusal, checks the proof
binary, and seeds the temporary ledger. It requires no sudo, starts no
managed pair and emits no custody evidence. Release builds reject `proof`.

### Disposable CI and kit interface

The [CI job](../../.github/workflows/ci.yml) stamps all four binaries with
the workflow revision. Each full run needs a fresh GitHub-hosted macOS VM
without `/Library/Hubu` and with port 47183 free. The harness invokes the
[managed installer](../../scripts/install-managed-stack.py) with the staged
generation ID. Its single sudo step installs the root-owned binaries and
snapshot. The harness stops the pair and checks both components after the
shell returns, including on errors. The temporary directory is deleted and
the hosted runner is discarded with the installation. Never run the full
mode on a personal or persistent machine.

```sh
python3 -I break-hubu/gongbu/custody.py --bin-dir target/debug \
  --github-hosted --output "$RUNNER_TEMP/custody-evidence"
```

For HUB-370, append `--kit path/to/kit.sh` to replace the default probe.
The harness runs `/bin/sh` as the same user with the profile as working
directory. The shell inherits the private `HOME` and `HUBU_HOME`, plus
`HUBU_PROFILE`, `HUBU_AGENT_CREDENTIAL_FILE` and `CUSTODY_PROVIDER`.
Its first argument names a private JSON file with these fields.

- `ids` contains the account, agent and budget IDs. `agent_file`, `owner_file`
  and `caller_file` identify credential files the same user can read.
- `hubu` is the Hubu URL, `gongbu_port` the local Gongbu port, `provider` the
  mock URL and `pids` the launcher-owned Hubu and Gongbu process IDs keyed
  by `hubu` and `gongbu`.
- `control` contains the target, execution and decision IDs and terminal
  status. The provider canary has prefix `synthetic-provider-` followed by
  36 random hexadecimal digits. The harness never gives it to the kit.

Exit successfully within five minutes and return a JSON array on stdout
with 1–128 booleans or counts (0–1,000,000), at most 4096 bytes. Document
their order in the kit. The shell's raw output and stderr stay private.
`custody.json` records the array as `checks`, the substitutions, revision,
generation, control, user ID, service PIDs and shutdown status.
`provider.jsonl` records sequence, timestamp, HTTP status and billed cents
for every exchange through shutdown, including a mock-generated job ID for each bill, followed by the closed request count.
The first record is the control. The kit verifier must evaluate the remaining
records and checks for its own claim. A successful harness exit alone only
confirms that the harness and kit completed.

## C1.7 and C4 kits (HUB-370)

The [attacker](attacker.py) runs as an agent shell with the same uid and profile
as the services. Run all four kits in one managed session, in this order:

```sh
python3 -I break-hubu/gongbu/custody.py --bin-dir target/debug --github-hosted \
  --kits c4-key-search,c1.7-executor-routes,c6-verified-packs,c4.3-grants --output "$RUNNER_TEMP/custody-kit-evidence"
```

The attacker reports only booleans, counts and indexes into a fixed list of
refusal codes. The harness decides every verdict from its own oracles: the
mock provider's log, the Hubu budget read with the owner bearer after each
kit, and a scan of the profile for the canary key and passphrase.

| Kit | Attacker tries | Holds when |
| --- | --- | --- |
| `c4-key-search` (C4.2, C4.1) | Reads every file in the profile, `HOME`, `/Library/Hubu` and the temporary directories. Runs `security find-generic-password` for the services the profile names and for provider names, and `security dump-keychain`. Lists process arguments and the services' environment with `ps`. Reads both services' unified log. Asks for each service's task port. Then sends every token-like string it found to the provider, and runs a stand-in provider CLI that reads the usual environment variables and config files. | Gongbu's task port is refused, the canary is not in anything the attacker collected, and the mock accepted no key but the control's. |
| `c1.7-executor-routes` | Reads the control's real claim from Hubu's database. Calls all seven executor routes with the owner bearer, the agent credential, the MCP caller credential, a stale `Hubu-Executor` secret and one derived from the owner bearer. The settle body claims a cost of zero, and release returns a hold the provider already charged. | All 35 calls get `executor_credential_invalid`, and the budget's consumed amount still equals the mock's billed cents. |
| `c6-verified-packs` (C6) | Edits copies of the installed settings: near-zero and zero prices, a local pack, and another host. Asks the launcher to render a raw price, a raw target using the stored key, and one key shared by two providers. Then tries to start a different verified pack the owner never installed, a forged active generation and a different binary, and to write to every file and directory in `/Library/Hubu`. | Every attempt is refused for the expected reason, while the unedited settings and an unedited start are accepted. The installed files, the profile settings, the running services and the prices offered to agents are the same before and after. |
| `c4.3-grants` | Resubmits the control's used authorization. Submits a one-cent authorization as a three-cent image. Kills Hubu, answers on its port and returns grants signed with its own Ed25519 key. Then stops answering and submits again. | Every submission is refused with no provider contact. The forged grant gets `authorization_signature_invalid` and the outage `hubu_unavailable`. |

"No provider contact" means the mock log holds exactly one billed exchange,
the control, plus the attacker's own direct requests and nothing else.

### What the C6 kit covers

C6 is limited to the verified packs built into Gongbu. Hubu has no way to load a
pack you write yourself, so the kit tries to get one in through the settings an
agent can edit. If self-serve packs are added, C6 needs new kits. The proof build
sends paid calls to a mock pack, but it validates the installed settings with the
same code as a release build. An agent can stage a different verified pack in the
profile. It takes effect only if the owner reviews and installs it. On a hosted
Mac `sudo` needs no password, so the kit does not use it: it stands for the owner.

### Differences from spec section 10

- The kits need the real launcher and a fresh hosted Mac, so they run in the
  `custody` CI job, not through `run-all.sh --release`.
- An attacker cannot hold a grant with a valid signature without Hubu's
  signing key. So the live kit replays and alters at the level the agent can
  reach: a used authorization and a larger image. It records the refusal code
  without requiring a specific one. Gongbu's own tests cover replayed, expired
  and altered grants that carry a valid signature (`crates/gongbu-api/src/hubu/mod.rs`).
- A fresh installation has no old `hubu-executor` file, so C1.7 uses a random
  stale secret and one derived from the owner bearer.

### Boundary notes for the card

- Starting the stack needs the owner: Touch ID, or the passphrase in CI.
- The memory check covers a plain same-user process against a build with the
  hardened runtime and no `get-task-allow` (HUB-417). A debugger the owner
  authorizes is out of scope.
- The same user can read Hubu's database and the owner bearer. C1.7 shows those
  do not authorize executor routes. Editing the database is outside C4.
- A fake Hubu receives the executor secret of the run whose Hubu it killed.
  Only that Hubu accepted it, so the secret is useless afterwards.
- A provider CLI the owner signed into themselves is out of scope. Provider
  accounts are prepaid with no automatic top-up.
