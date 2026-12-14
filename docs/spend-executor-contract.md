# Spend Executor Contract

> This v5 contract maps one authorization to one potentially billable executor
> call. Multi-call tasks use multiple independent v5 operations.

Only the launcher-managed Gongbu receives an executor credential. Hubu
controls spend and Gongbu performs the work. Start both with `hubu stack start`.

Gongbu can implement this contract for model calls, image generation, or other
vendor-backed work. Hubu does not receive vendor credentials, provider payloads,
prompts, or artifact contents. It does retain exact cost, the complete frozen
pricing snapshot, and compact provider and artifact references needed for
settlement auditability.

## Protocol Version

The current version is `hubu-spend-executor-v5`. Agents and executors can
discover its machine-readable guidance from either public route:

```http
GET /spend/executor/guidance
GET /.well-known/hubu-spend-executor.json
```

V5 requires a signed claim grant before provider access. It retains
[exact amounts](#v45-exact-amounts) and the existing settlement and release
bodies. Both discovery routes list v5 alone in `supported_protocol_versions`.
Hubu rejects v4.5, v4.4 and unversioned validate or claim requests with
HTTP 400 and names the required version. Upgrade the paired services together.
Resolution remains a read-only token lookup.

V4.4 identifies executor claims by the `spend_auth_token_id` and finalization
by the `claim_id` Hubu issued; see
[v4.4 executor request identity](#v44-executor-request-identity).
It is intentionally startup-incompatible with v4.3, and a v4.3 executor must
migrate its request shapes.

The precise-cost fields were added within `hubu-spend-executor-v4.3` and remain in v4.4. They add a precise
integer external-cost object, preserves the complete frozen pricing snapshot,
and separates exact provider cost from the conservatively rounded number of
cents charged to a Hubu budget. Normal and human-reconciled billed settlement
use the same validation and rounding. Callers may still send the cents-only
receipt field described below while they migrate to the precise object.

V4.3 renamed Hubu's `workload_profile` field to `lease_profile`, made the
authorization TTL global, and limited each lease profile to its claim TTL.
Gongbu workload types remain independent execution-plane identities and no
longer have to equal a Hubu lease profile. The breaking payload and guidance
shape makes v4.3 intentionally startup-incompatible with v4.2.

V4.2 introduced the read-only `POST /spend/executor/resolve` capability used
for token-only executor admission.

This page is the single normative description of the executor protocol
(authorize, resolve, claim, then settle or release). The
[spend lifecycle](spend-lifecycle.md) gives the concept overview, and
[Gongbu execution](gongbu-execution.md) describes how the first-party executor
implements it.

## Executor authentication

Each process consumes one `hubu-bootstrap/v1` frame on stdin at startup.
The [wire contract](../crates/stack-bootstrap/src/lib.rs) binds a random
16-byte run ID to each service's material. Hubu receives a SHA-256 digest and
the Ed25519 signing seed. Gongbu receives the 32-byte executor secret and
the matching verification key. EOF terminates the frame. A missing, wrong-role,
wrong-version, truncated or extra frame fails startup with `bootstrap_invalid`.

Gongbu sends `Authorization: Hubu-Executor <64 lowercase hex digits>` for
validate, resolve, claim, claim status, reconciliation queue, and executor
settle and release. Hubu hashes the decoded secret and checks the digest
in constant time. Bearers fail on these routes with `executor_credential_invalid`.
The executor scheme fails on every other route, including public discovery.
Restart the pair together to rotate credentials. There is no grace period.

The owner CLI and UI use read-only `GET /spend/claims/show?claim_id=...`
and `GET /spend/claims/reconciliation`. Human finalization requires the
owner credential and confirmation. The MCP caller file cannot authorize
any executor operation.

The [executor conformance suite](executor-conformance.md) exercises the
versioned v5 fixture corpus against a real `hubu-server` and checks Gongbu's
refusals against a counted mock transport.

The unified MCP continuation binding remains independent of
the v4.3 cost fields. It makes the existing `auth_token_id` /
`spend_auth_token_id` the agent-visible continuation identifier for one private
normalized operation. The private `operation_key` stays with the platform,
the unified MCP router and Hubu. No executor receives this private value.
The signed grant uses a decision-derived identifier. Gongbu identifies an
execution by Hubu's `decision_id` (one decision, one authorization, at most
one provider call). That identity also seeds the vendor idempotency key.
Gongbu claims by the continuation token and finalizes by claim ID.

V5 retains V3's immutable, platform-provided `operation_key` from authorization
through claim and finalization. Hubu stores authorization record state under
`(agent_id, operation_key)`. Retrying with the same key and scope returns that
same authorization record. Two agents owned by the same user may use the same operation
key; one agent may not reuse an operation key for different work.
V2's separate `executor_execution_id` is no longer part of the public contract.
V4 adds durable provider receipts and actual-cost settlement to V3's exclusive
claims, owner-scoped lookup, and human-gated reconciliation. Settlement consumes
the conservative budget charge derived from exact vendor cost and releases the
remainder of the authorized maximum.
`POST /spend/executor/validate` remains available for scope inspection, but
validation alone does not authorize irreversible work.

## Admission rejection before claim

When Gongbu definitively rejects the initial execution admission with a permanent
`invalid_request`, no claim exists. The trusted unified MCP router cancels the
unclaimed reservation through a separate backend operation:

```http
POST /spend/void
Authorization: Bearer <Hubu backend bearer>
Content-Type: application/json

{
  "spend_auth_token_id": "<bound authorization token>",
  "account_id": "<bound agent account>",
  "operation_key": "<router's private operation key>"
}
```

This route requires the authenticated owner, account, token and private
operation key to match the same authorization. The router retains the random
private key; it is never accepted as a model-supplied argument or exposed in a
public operation result. There is no agent-facing void MCP tool. Gongbu keeps
using the token-only executor routes and does not receive the private key.

Hubu atomically revokes an unused, unrevoked, unclaimed token and returns the
entire frozen hold to its budget in one SQLite write transaction. Claim creation
checks persisted token and hold state under the same write lock. If void wins,
claim refuses the revoked token. If claim wins, void returns HTTP 409 with
`error_code: authorization_not_voidable` and leaves the claimed hold unchanged.
The same conflict also applies to already used or finalized authorizations.
Repeating a completed void returns HTTP 200 with `idempotent_replay: true` and
does not credit the budget twice. No provider charge, receipt or ledger posting
is created.

Authorization history and `hubu watch` show status `released` and
`release_reason: executor_rejected_before_claim`. The router durably records
the original admission failure and pending cleanup together; it retries a lost
void response after restart without redispatching Gongbu or re-authorizing the
operation. Replaying the original call retains the same failed result. A
corrected request needs a new call identity.

Timeouts, malformed replies, retry exhaustion, observation errors and other
ambiguous outcomes keep the existing expiry and observation paths. A definitive
rejection after an earlier ambiguous dispatch also keeps its hold. The router
never infers that no claim exists from a missing execution ID alone. Ordinary
executor `release` remains identified exclusively by `claim_id`.

## V4.5 Exact Amounts

Hubu accounts every budget, hold and settlement in micro-units: 10^-6 of the
authorization's currency, `usd` or `usdc`. Budgets are per currency, so an
authorization only ever reserves a budget in its own currency. See
[Amounts in the Hubu HTTP API](api-amounts.md).

A v5 executor names its contract and sends the exact authorized amount on
`POST /spend/executor/validate` and `POST /spend/executor/claim`. The latter also requires `target` and `cost_hash` as shown in the claim example below.

```json
{
  "spend_auth_token_id": "00000000-0000-4000-8000-000000000123",
  "account_id": "aga_example",
  "contract_version": "hubu-spend-executor-v5",
  "amount": {"units": "5000", "scale": 6, "currency": "usd"}
}
```

- `units` is an integer string of 10^-`scale` of `currency`. `scale` must be
  `6`. Copy the `amount` that `POST /spend/executor/resolve` returned; its
  informational `display` member may be echoed and is ignored.
- Hubu rejects a missing or different `scale`, an unknown `contract_version`,
  and a request that sends `amount_cents` as well as `amount`.
- The amount and currency must equal the authorization exactly. A mismatch is
  rejected with the existing `payment request does not match authorized
  spend` error, so the sub-cent authorization above cannot be claimed as
  `5001` units or as `usdc`.

Gongbu admits only an authorization equal to its exact price or that price
rounded up to a cent. It claims with the exact authorized amount.

Executor responses carry both forms. `amount` is
the exact money object `{units, scale, currency, display}` and `amount_cents`
is the conservative cent projection. Settlement receipts already carry the
exact provider cost with its own scale (see below).

## V4.4 Executor Request Identity

An executor identifies its operation only by values Hubu gave it: it claims
with the authorization continuation (`spend_auth_token_id`), and it settles or
releases by the `claim_id` that claim returns. It never sends `operation_key`
or `agent_id` on executor routes, and it does not need to read them from
`resolve`.

| Route | Identity | Rejected |
| --- | --- | --- |
| `POST /spend/executor/claim` | `spend_auth_token_id`, plus account, amount, scope, target and cost digest | `operation_key`, `agent_id` |
| `POST /spend/executor/settle` | `claim_id`, plus `receipt` | `spend_auth_token_id`, `operation_key`, `agent_id` |
| `POST /spend/executor/release` | `claim_id` | `spend_auth_token_id`, `operation_key`, `agent_id`, `receipt` |

```json
{"claim_id":"00000000-0000-4000-8000-000000000456","receipt":{"…":"…"}}
```

Rules:

- **Claim:** Hubu derives the operation key, agent, task and reason from the
  stored decision. The account, amount and scope assertions remain, so the
  executor still proves it is claiming exactly the work it priced.
- **Settle and release:** identified by `claim_id` only. An executor that
  lost the claim response replays the identical claim, using the same token,
  to recover it. A claim replay returns the existing claim, including its
  terminal state, even after the authorization expires.
  - Owner checks apply: another owner's claim is reported as unknown.
  - Sending `spend_auth_token_id` is rejected with that recovery guidance.
  - The retired v4.3 `agent_id` + `operation_key` identity is rejected, alone
    or mixed with `claim_id`.
- **Replay:** an identical settlement or release returns the stored result. A
  changed receipt is rejected. Budget, holds and ledger postings are never
  applied twice.
- **Human reconciliation:** unchanged. It uses `claim_id`, `provider_reference`
  and `evidence` with the separate capability. Adding executor identity fields
  to that shape is rejected.
- **Responses** omit the private operation key. Only the grant contains a
  field named `operation_key`, derived from the public decision ID.

## Signed claim grants

The [wire types](../crates/stack-bootstrap/src/grant.rs) define the v5
claim response. Hubu signs only the `grant` object with the startup Ed25519
private key. The sibling `signature` encodes the 64 signature bytes in
lowercase hexadecimal. Canonical bytes are compact UTF-8 JSON with object
keys sorted recursively in lexicographic order. No trailing newline,
floating-point grant fields or optional display strings participate.

| Grant field | Source and check |
| --- | --- |
| `grant_version`, `stack_run_id` | `hubu-claim-grant/v1` and this startup frame's 16-byte run ID in lowercase hex |
| `spend_auth_token_id`, `claim_id` | The admitted authorization and Hubu's claim for it |
| `account_id`, `agent_id` | Hubu's public IDs, checked against the admission snapshot |
| `operation_key`, `target` | `hubu-decision:<decision_id>` and Gongbu's canonical workload/provider/adapter/model target |
| `max_amount` | Exact authorized `units` string, `scale` 6 and lowercase `currency`. Gongbu enforces its frozen price within this ceiling. |
| `scope_hash` | Lowercase SHA-256 hex of canonical JSON containing `execution_scope` and `cost_hash` |
| `expires_at`, `nonce` | RFC 3339 deadline at the earlier of claim expiry and ten minutes from claim, plus 16 random bytes in lowercase hex |

Hubu checks the account, amount and execution scope against the authorization.
Gongbu supplies `target` and `cost_hash` with the claim. The latter is lowercase
SHA-256 hex over [Gongbu's canonical execution inputs](../crates/gongbu-api/src/hubu/grants.rs).
These include the execution ID, workload, provider, adapter, model, configuration
version and digest, normalized input and schema version, and pricing snapshot and
schema version. Hubu receives only the digest of these inputs.

Gongbu checks the signature and stack run first, then expiry, then the signed
fields against the admitted execution. Finally a unique token in
`hubu_claim_grants` admits only one grant. The refusal codes in that order are
`authorization_signature_invalid`, `authorization_expired`,
`authorization_mismatch` and `authorization_replayed`. Report a refusal to the
owner and do not retry another way. Gongbu reads no provider secret for
that execution and makes no provider call on rejection.

An identical active claim retry in the same run returns the original grant
until its deadline. A different target or digest fails with HTTP 400 during
that window. Hubu keeps this replay cache in memory only. Expired, terminal
and previous-run claims can return claim state without a grant. A claim
inspection never grants permission to spend. Unclaimed authorizations survive
a restart until their original expiry and receive a grant under the new key
on their first successful claim. Already submitted work can settle or release
by claim ID using the current executor credential.

Gongbu verifies the stored grant again before submission. The token can
enter submission once. Neither grant expiry nor a restart resets this marker.

### Read-only recovery of a submitted operation

Hubu records the SHA-256 digest of the canonical signed envelope
(`grant` and `signature`) against the claim before returning the original
grant. The digest survives a restart without retaining an old signing key.

Gongbu can resume polling and downloading results after grant expiry or
key rotation only for a submitted operation. It checks the original grant
fields against the frozen execution, the durable submission marker and the
one accepted provider attempt. When the provider accepts the job, Gongbu
commits a digest alongside its [operation checkpoint](../crates/gongbu-api/src/execution/mod.rs).
That digest covers the attempt ID, operation including request ID, provider
operation ID, polling host, recovery context and deadline, and checkpoint
time. The original deadline still applies.

Gongbu requests a fresh inspection with the current executor credential.

```http
GET /spend/executor/claim?claim_id=CLAIM_ID&poll_nonce=NONCE&operation_hash=DIGEST
```

Both extra parameters are required together. The nonce is 16 fresh random
bytes and the operation digest is 32 bytes, both in lowercase hex. Hubu
checks the claim, token, hold and remaining lease. For an active claim with
the original binding, it adds `poll_inspection` to the claim response.

- `inspection` contains `inspection_version` (`hubu-poll-inspection/v1`),
  `stack_run_id`, `claim_id`, `grant_hash`, `poll_nonce`, `operation_hash`,
  `claim_expires_at` and `expires_at`. The inspection expires in ten seconds
  or at the claim lease deadline, whichever comes first.
- `signature` signs the canonical inspection with the current run's Ed25519
  key, using the same encoding as a grant. Hubu echoes the operation digest.
  Gongbu must verify the checkpoint itself.

Gongbu checks the current signature, run, challenge, both digests, deadlines
and active claim before resuming. A missing or invalid proof, an unreachable
Hubu, a terminal or expired claim, or a changed checkpoint blocks the read
and leaves any outstanding hold for reconciliation. The inspection never
renews a grant or authorizes submission. An inline download without a
checkpoint stays subject to the original submission checks.

## Multiple Invocations In One Agent Task

The agent platform orchestrates tasks that need more than one model or provider
invocation. It creates a separate v5 spend operation for every call that may
produce a distinct vendor charge:

```text
agent task
├── operation A: authorize -> claim -> invoke -> settle or release
├── operation B: authorize -> claim -> invoke -> settle or release
└── operation C: authorize -> claim -> invoke -> settle or release
```

Each operation has a unique, durable `operation_key` and an immutable invocation
scope consisting of its merchant, maximum amount, lease profile, and
operation purpose. An HTTP retry of the same provider invocation reuses that
operation. A retry or alternate model call that may create another charge uses
a new operation key and requires a new authorization.

The platform may retain a shared task identifier to correlate operations,
artifacts, and presentation. Hubu does not treat that correlation identifier as
a pooled allocation: v5 enforces each operation maximum and the authoritative
agent budget, not a separate task-level aggregate ceiling.

One authorization covering several charges under a shared maximum is outside
v5 and requires a new protocol version.

Precise costs also remain operation-scoped. Two provider settlements keep two
independent exact receipts, frozen pricing snapshots, ceiling conversions,
holds, and idempotency identities. Hubu never combines sub-cent amounts across
operations to change either operation's conservative budget charge.

## Boundary

Hubu is responsible for:

- agent and owner identity
- policy evaluation and spend authorization tokens
- authoritative authorization record state keyed by agent and operation
- one agent-budget hold per spend decision
- exclusive executor claims and claim leases
- exact-cost validation, conservative budget settlement, and release of unused
  authorization
- durable provider request, complete frozen price/model snapshot, and artifact
  references
- audit events for spend state transitions
- durable provider references and evidence for human reconciliation decisions

Inside Hubu, `hubu-core::app::ExecutorClaimService` owns claim creation,
owner-scoped lookup, reconciliation queue selection, executor settlement or
release, and human reconciliation orchestration. The HTTP API remains the
transport and authentication boundary, while the SQLite repository atomically
commits receipt, claim, token, hold, and budget-balance transitions.

Agent platforms or orchestrators are responsible for:

- supplying one stable, namespaced `operation_key` for each logical operation
- reusing that key for every authorization retry
- keeping operation identity outside the language model's conversational memory

Executors are responsible for:

- storing vendor API keys and other execution secrets outside Hubu
- persisting the `spend_auth_token_id` before claiming, claiming by it, and
  settling or releasing by the returned `claim_id` (replaying the identical
  claim recovers a lost `claim_id`); executors never send the private
  `operation_key`
- claiming Hubu authorization before irreversible work
- calling vendors or tools
- reporting the exact vendor cost with a provider request ID, complete frozen
  price/model snapshot, and artifact reference
- settling after billable work or releasing before billable work

## Precise External Cost and Budget Conversion

V4.3 represents an external vendor cost as an integer coefficient, a decimal
scale, and an ISO currency code. The value is `amount × 10^-scale` currency
units:

```json
{
  "amount": 4000001,
  "scale": 6,
  "currency": "usd"
}
```

This example is exactly USD 4.000001. `amount` is a non-negative JSON integer
that must fit Hubu's signed 64-bit checked integer representation; `scale` is
an integer from 0 through 18. The currency is `usd` or `usdc` and must equal
the hold's currency. Input accepts the code case-insensitively, and Hubu
canonicalizes it to lowercase in persisted and response representations. Parsing, comparison,
multiplication by powers of ten, and conversion must use checked integer
arithmetic. Floating point is never permitted.

Hubu budgets account in micro-units (scale 6). For an exact non-negative cost
in the authorized currency, Hubu computes `budget_charge` by rounding toward
positive infinity exactly once:

```text
scale > 6: ceil(amount / 10^(scale - 6))
scale = 6: amount
scale < 6: amount × 10^(6 - scale)
```

Every exponentiation, multiplication, addition, and division is checked for
overflow. Costs at scale 6 or coarser are charged exactly; only digits beyond
the sixth decimal round up, so settlement never understates governed
consumption. `budget_charge` is returned as an exact scale-6 money object. Hubu does
not round individual pricing components and then add them; Gongbu preserves and
evaluates its exact frozen pricing snapshot, and Hubu converts the final exact
vendor cost once.

For USD, the boundary behavior is deterministic:

| Exact `actual_vendor_cost` | `budget_charge` | µ units | Result against a 5.00 maximum |
| --- | ---: | ---: | --- |
| `{amount: 0, scale: 6}` | 0.00 | 0 | accepted |
| `{amount: 1, scale: 6}` | 0.000001 | 1 | accepted; exact micro-unit |
| `{amount: 1, scale: 7}` | 0.000001 | 1 | accepted; rounded up to a micro-unit |
| `{amount: 10000, scale: 6}` | 0.01 | 10000 | accepted; exact one cent |
| `{amount: 10001, scale: 6}` | 0.010001 | 10001 | accepted; just above one cent |
| `{amount: 5000000, scale: 6}` | 5.00 | 5000000 | accepted at the exact maximum |
| `{amount: 5000001, scale: 6}` | 5.000001 | 5000001 | normal settlement rejected; reconcile |

The receipt stores the exact `actual_vendor_cost` amount and original scale,
plus the canonical USD code and complete `price_model_snapshot` supplied by
Gongbu. Hubu preserves the snapshot as a complete semantic JSON value; it does
not promise to retain source whitespace or object-key order, and it does not
project, truncate, or recompute the fields. The snapshot is evidence, not
permission to change price after authorization. Its currency must agree with
the exact cost and authorization, and an identical retry must supply the same
JSON value. A numerically equal cost encoded with a different amount or scale
is changed receipt data and conflicts after settlement.

Hubu advertises `executor_receipt_cost_basis_v1: true` on `/version`.
Gongbu requires this capability during startup/readiness compatibility checks
before accepting paid work, so an older Hubu cannot first accept a generation
and then reject its provenance-bearing settlement receipt.

Receipts also accept an additive `cost_basis`: `provider_reported`,
`catalog_usage`, `frozen_quote`, or `legacy_unspecified` (the default for old
receipts). This value is persisted and participates in idempotency checks.
The existing `actual_vendor_cost` request field remains the compatibility name
for the amount to settle; it must be interpreted with `cost_basis`. New
response and history projections expose `settlement_amount` and an optional
`provider_actual_cost`, which is populated only for `provider_reported`.
A quote is never labeled provider-confirmed. Historical receipts without
provenance remain `legacy_unspecified`; their payloads are not rewritten.

Gongbu uses the exact frozen pricing quote when an expected reported cost is
missing or null, and records `frozen_quote`. It validates delivered usage and
both the quote and authorization bounds before settlement. Invalid reported
cost still requires reconciliation; valid artifacts are retained independently.

For v4.3 input compatibility, a receipt may instead supply
`actual_vendor_cost_cents`. Hubu maps that non-negative integer to
`actual_vendor_cost = {amount: actual_vendor_cost_cents, scale: 2, currency:
usd}` before validation and persistence. The frozen snapshot and authorization
must also identify USD. A request must not
supply both forms. New callers use `actual_vendor_cost`; v4.3 responses return
the precise form and explicit budget accounting money objects. General cent
response projections have been removed; only the executor authorization
`amount_cents` projection remains.

## Lease Profiles

The authorization request selects a `lease_profile`. Hubu snapshots that
profile into the spend decision, so the executor cannot exchange a short job for
a longer claim lease. The global authorization TTL controls how quickly any
authorized operation must start; the selected profile controls how long the
claimed execution may run.

Operators configure one authorization start window and a bounded set of lease
profiles with `HUBU_LEASE_CONFIG` pointing to a YAML file:

```yaml
authorization_ttl_seconds: 300
default_lease_profile: interactive
lease_profiles:
  interactive:
    claim_ttl_seconds: 900
  long_running:
    claim_ttl_seconds: 3600
  batch:
    claim_ttl_seconds: 14400
```

## Operation Key Generation and Storage

The agent platform or orchestrator—not the language model—owns the operation
key lifecycle. It should use a durable platform operation ID with a namespace,
for example `codex:tool-call:01J...`. If the platform has no suitable ID, its
adapter should generate and persist an opaque key before the first attempt.
Operation keys are compared case-sensitively after trimming whitespace.

Hubu is the authoritative store for authorization record state under the agent-scoped key.
Replaying authorization with the same agent, operation key, and scope recovers
the decision, token, hold, and current authorization record state. Claim and finalization
use that same key.

Hubu journals immutable, monotonically numbered authorization attempts beneath
the stable key. A changed scope is admitted only when every prior attempt has an
explicit terminal denial and no token, pending approval, hold, claim, dispatch,
payment, or settlement side effect exists. Admission uses an immediate SQLite
transaction, so process-local locking is not the concurrency authority. Exact
scope replay can recover any historical attempt, including a denial that
precedes a later allowed attempt.

Do not derive the operation key from mutable request fields, generate it inside
a retry loop, or ask the model to invent or remember it. A reusable skill can
teach the protocol, but enforcement belongs in the platform adapter or SDK and
Hubu's database constraints.

The unified Hubu MCP transport derives this key from supported trusted harness
call metadata, persists the normalized identity in its own SQLite registry, and
rejects identity collisions before backend access. Direct HTTP and diagnostic
CLI clients still supply an explicit key; this contract defines the server-side
invariant every adapter must satisfy.

Hubu rejects unknown profiles and non-positive durations during startup or
authorization. The effective lease configuration is published in executor
guidance.

## Flow

1. An agent asks Hubu to authorize a scoped executor action:

   ```http
   POST /spend/authorize
   ```

   ```json
   {
     "operation_key": "codex:tool-call:01JABC123",
     "account_id": "aga_example",
     "amount": "5.00",
     "currency": "usd",
     "task_id": "release:artwork",
     "execution_scope": {
       "schema_version": 1,
       "provider": "provider:google:gemini-developer",
       "executor": "executor:gongbu:image",
       "capability": "capability:image:generate",
       "billing_merchant": "merchant:google"
     },
     "reason": "hubu-logo-demo",
     "lease_profile": "long_running"
   }
   ```

   Hubu returns the original `operation_key`, `auth_token_id`, decision, and
   frozen agent-budget hold. Retrying the same operation key and scope returns
   those same records. After a side-effect-free terminal denial, a corrected
   scope may append a new revision under the same key. Once any revision is
   pending approval, allowed, or side-effect-capable, changed scope is rejected.
   Another agent may independently use the same operation key.

   Every response includes `revision`, `idempotent_replay`, `attempt_history`,
   and `retry_guidance`. Retry guidance has one machine-readable action:
   `reuse_operation_key`, `replay_exactly`, or `create_new_operation`.

   When policy returns `needs_approval`, the response also includes a durable
   `approval` object:

   ```json
   {
     "decision": "needs_approval",
     "auth_token_id": null,
     "approval": {
       "approval_request_id": "<spend decision id>",
       "status": "pending",
       "review": {
         "operation_key": "codex:tool-call:01JABC123",
         "account_id": "aga_example",
         "agent_id": "agt_example",
         "amount": {"units":"5000000","scale":6,"currency":"usd"},
         "currency": "usd",
         "lease_profile": "long_running",
         "reason": "hubu-logo-demo",
         "policy_summary": "policy defaulted to needs_approval because no automatic-allow rule matched"
       }
     }
   }
   ```

   No token, hold, claim, payment, or provider work exists while approval is
   pending. The client shows the complete `approval.review` object to the human
   and waits for an explicit decision. It may recover the durable state with:

   ```http
   GET /spend/approval?approval_request_id=<spend decision id>
   ```

   The owner's client then submits exactly one decision:

   ```http
   POST /spend/approval/resolve
   ```

   ```json
   {
     "approval_request_id": "<spend decision id>",
     "decision": "approve"
   }
   ```

   The agent credential is refused on this route. With the owner credential,
   `approve` makes `hubu-server` ask the owner to confirm on the Mac (Touch ID)
   for each approval, and `deny` needs no confirmation
   (see [owner presence](owner-presence.md)). An agent may instead call
   `POST /spend/approval/prompt` after the owner says yes in chat; only the
   owner's confirmation approves. `decision` is `approve` or `deny`. Approval reserves the original immutable
   maximum and returns the normal authorization token; it never invokes the
   provider. Denial is terminal for that immutable request. Repeating the same
   resolution or exact authorization request returns the stored result, while
   a conflicting resolution is rejected. The unified MCP router synchronizes a
   decision made through either MCP or the CLI into its public-handle status;
   approved governed work starts only when `hubu_resume_operation` separately
   resumes the stored immutable intent.

   `operation_key`, `task_id`, and `reason` are independent. The first is the
   trusted financial/idempotency identity, the second is an optional trusted
   external correlation, and the third is human-readable authorization and
   audit context. For compatibility, an absent `task_id` maps `reason` into the
   stored task ID; explicit null means no task correlation.

   ```json
   {
     "operation_key": "codex:tool-call:01JABC123",
     "decision": "allow",
     "auth_token_id": "00000000-0000-4000-8000-000000000123"
   }
   ```

2. The agent sends only `spend_auth_token_id` plus execution intent and target
   selection to canonical `POST /v2/executions` with `schema_version: 2`. New
   callers select one opaque `target_id` from `GET /v2/execution-targets`.
   Provider, adapter, model, and workload routing fields are not accepted from
   the caller. The request
   does not repeat account, operation key, money, typed scope, task ID, reason,
   lease profile, or expiry.

   The v1 execution-creation route is retired. Existing v1 GET observation
   routes remain available.

   On the unified MCP surface, the router first requires the continuation ID to
   match exactly one allowed normalized operation and binds the first canonical
   execution intent to it. It rejects changed intent or any model-authored
   operation identity, endpoint, credential, retry control, trusted `task_id`,
   or protected lifecycle state before the Gongbu request. The public operation
   handle remains visible for correlation but is not authority and is not an
   execution-creation input.

   Target discovery is read-only and installation-authenticated. Its compact
   execution-scope selector is safe to copy into Hubu authorization, while its
   exact price components and supported image-size selectors let the agent
   form a matching amount and runtime request. Discovery omits credentials,
   endpoints, headers, adapter settings, and configuration revisions.

3. Before persistence, the executor performs a read-only resolution:

   ```http
   POST /spend/executor/resolve
   ```

   ```json
   {"spend_auth_token_id":"00000000-0000-4000-8000-000000000123"}
   ```

   Hubu returns the authoritative authorization snapshot without claiming it.
   For a new execution, its account and agent are the authoritative attribution;
   the executor caller credential contributes no execution identity. The
   executor independently derives its operator-controlled target, workload,
   typed scope, and catalog price. Before persisting that attribution snapshot,
   it requires the authorized typed scope to equal its derived scope and the
   authorized amount and currency to equal the catalog price. The executor
   never receives the private operation key; Gongbu's request schema rejects
   an `operation_key` field rather than comparing it.

   Before this resolution, the executor checks for a persisted execution by the
   same token. An exact immutable request replays locally even after the token
   was claimed or settled, without resolving Hubu again. A changed request
   conflicts. The persisted execution agent is used for claim settlement or
   release.

   Gongbu's HTTP response reports the `spend_auth_token_id` the execution
   consumed. The unified MCP router verifies it against the continuation it
   bound to the normalized operation, then persists Gongbu's execution ID and
   lifecycle state. Gongbu never learns the private operation key. As defence
   in depth, the router still removes any `operation_key` field or
   `hubu:operation:v1:` value from agent-facing content. A returned execution
   or continuation conflict fails closed. Exact replay can only recover the same Gongbu
   execution; payload-similarity inference and ambiguous provider retry remain
   out of scope.

4. After persistence and before irreversible work, the durable executor claims
   the authorization:

   ```http
   POST /spend/executor/claim
   ```

   ```json
   {
     "spend_auth_token_id": "00000000-0000-4000-8000-000000000123",
     "account_id": "aga_example",
     "contract_version": "hubu-spend-executor-v5",
     "target": "image_generation/google/gemini_developer_image/gemini-image-v1",
     "cost_hash": "79da5ede635709209507f84b27a2a4bace86974db69b2591af8205717bc66333",
     "amount": {"units": "5000000", "scale": 6, "currency": "usd"},
     "execution_scope": {
       "schema_version": 1,
       "provider": {"id":"provider:google:gemini-developer","display_name":"Google Gemini Developer API"},
       "executor": {"id":"executor:gongbu:image","display_name":"Gongbu image executor"},
       "capability": {"id":"capability:image:generate","display_name":"Generate image"},
       "billing_merchant": {"id":"merchant:google","display_name":"Google"}
     }
   }
   ```

   Hubu accepts only if the token is unexpired, unused, unrevoked, unclaimed,
   matches the authorized operation and scope, and has a frozen agent-budget
   hold. Hubu resolves task ID and reason from the stored authorization rather
   than trusting executor input. A legacy executor may send `task_id` as a
   compatibility assertion, but a mismatch is rejected. A retry with the same
   token returns the existing claim, including its terminal state if it has
   already been settled or released. Hubu derives the operation key from the
   stored decision; sending `operation_key` or `agent_id` is rejected.

   The version-1 typed scope, the version-2 scope that adds `model` and
   `image_size`, and legacy migration behavior are specified in
   [trusted execution scope](spend-lifecycle.md#trusted-execution-scope). An
   executor claims with the authorized scope in the version it was issued;
   Gongbu admits a version-2 authorization only when its model and size equal
   the execution's. New callers omit `merchant`.

   Claiming moves the hold to `claimed` and extends its expiry to
   `claim_expires_at`. The claim may remain active after the original
   authorization expires.

5. Gongbu verifies the signed grant before obtaining the provider credential and performing work.

6. After irreversible billable work succeeds, the executor settles:

   ```http
   POST /spend/executor/settle
   ```

   ```json
   {
     "claim_id": "00000000-0000-4000-8000-000000000456",
     "receipt": {
       "actual_vendor_cost": {
         "amount": 4000001,
         "scale": 6,
         "currency": "usd"
       },
       "provider_request_id": "provider-request-abc123",
       "price_model_snapshot": {
         "schema_version": 2,
         "provider": "example-image-provider",
         "model": "image-model-v1",
         "catalog_version": "prices-2026-08-28",
         "catalog_digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "pricing_rule_id": "image-model-v1",
         "components": [{
           "unit": "image",
           "rate_numerator_minor": 4000001,
           "rate_denominator": 10000,
           "quantity": 1
         }],
         "exact_estimate_numerator": "4000001",
         "exact_estimate_denominator": "10000",
         "estimated_amount_minor": 401,
         "currency": "USD"
       },
       "artifact_reference": "artifact://hubu-logo.png"
     }
   }
   ```

   Hubu persists the exact USD 4.000001 receipt and complete pricing snapshot,
   marks the claim settled and token used, consumes exactly 4.000001 (projected
   as 401 legacy cents), and releases the 0.999999 remainder in one SQLite write
   transaction. A normal executor settlement is accepted only when its checked
   `budget_charge` does not exceed the 5.00 authorized maximum. Hubu resolves the claim
   from the `claim_id`, so an identical retry returns the original
   `settlement_id` and receipt even if the caller lost the response. A retry
   with any changed exact-cost, currency, scale, snapshot, provider, or artifact
   data is rejected, and budget is not consumed twice.

   If a confirmed provider charge converts to more than the authorized maximum,
   Hubu rejects normal settlement without consuming or releasing the hold.
   Gongbu keeps the immutable exact provider-attempt cost, frozen pricing
   snapshot, provider reference, and attempt evidence, marks the execution
   `reconciliation_required`, and never repeats provider work merely because
   settlement was rejected. After the claim lease expires, a human can
   reconcile the legitimate billed overrun through the separately authorized
   path below.

7. If no irreversible billable work occurred, the executor releases without a
   receipt:

   ```http
   POST /spend/executor/release
   ```

   ```json
   {
     "claim_id": "00000000-0000-4000-8000-000000000456"
   }
   ```

   Hubu atomically marks the claim released and token revoked while returning
   the held amount to the remaining budget. An identical release retry returns
   the stored terminal state without returning the budget twice.

## Claim Response

The common state below also appears on inspection. A new successful
`POST /spend/executor/claim` adds the top-level `grant` and `signature`
defined in [signed claim grants](#signed-claim-grants).

```json
{
  "claim_id": "uuid",
  "lease_profile": "long_running",
  "status": "claimed",
  "claimed_at": "2026-07-20T12:04:00Z",
  "claim_expires_at": "2026-07-20T13:04:00Z",
  "finalized_at": null,
  "settlement_id": null,
  "reconciliation_required": false,
  "reconciliation_outcome": null,
  "provider_reference": null,
  "evidence": null,
  "reconciled_at": null,
  "reconciled_by_user_id": null,
  "spend": {
    "spend_auth_token_id": "uuid",
    "decision_id": "uuid",
    "account_id": "aga_...",
    "agent_id": "agt_...",
    "amount": {"units": "5000000", "scale": 6, "currency": "usd", "display": "5.00"},
    "amount_cents": 500,
    "currency": "usd",
    "merchant": null,
    "execution_scope": {
      "schema_version": 1,
      "provider": {"id":"provider:google:gemini-developer","display_name":"Google Gemini Developer API"},
      "executor": {"id":"executor:gongbu:image","display_name":"Gongbu image executor"},
      "capability": {"id":"capability:image:generate","display_name":"Generate image"},
      "billing_merchant": {"id":"merchant:google","display_name":"Google"}
    },
    "task_id": "hubu-logo-demo",
    "reason": "Generate the Project Hubu logo",
    "lease_profile": "long_running",
    "status": "claimed",
    "expires_at": "2026-07-20T12:05:00Z",
    "budget_hold": {
      "hold_id": "uuid",
      "budget_id": "bgt_...",
      "status": "claimed",
      "amount": {"units":"5000000","scale":6,"currency":"usd"},
      "consumed_amount": {"units":"0","scale":6,"currency":"usd"},
      "frozen_amount": {"units":"5000000","scale":6,"currency":"usd"},
      "remaining_amount": {"units":"0","scale":6,"currency":"usd"}
    }
  }
}
```

`spend.expires_at` is the original authorization deadline;
`claim_expires_at` is the separate execution lease.

The authenticated owner can inspect any claim, including terminal claims:

```http
GET /spend/executor/claim?claim_id=CLAIM_ID
```

The response includes `reconciliation_required`, terminal settlement details,
and any stored reconciliation outcome, provider reference, evidence, resolving
user, and timestamp.

## Settlement Response

```json
{
  "settlement_id": "uuid",
  "claim_id": "uuid",
  "status": "settled",
  "receipt": {
    "actual_vendor_cost": {
      "amount": 4000001,
      "scale": 6,
      "currency": "usd"
    },
    "authorized_max": {"units": "5000000", "scale": 6, "currency": "usd", "display": "5.00"},
    "budget_charge": {"units": "4000001", "scale": 6, "currency": "usd", "display": "4.000001"},
    "released_amount": {"units": "999999", "scale": 6, "currency": "usd", "display": "0.999999"},
    "overrun_amount": {"units": "0", "scale": 6, "currency": "usd", "display": "0.00"},
    "currency": "usd",
    "provider_request_id": "provider-request-abc123",
    "price_model_snapshot": {
      "schema_version": 2,
      "provider": "example-image-provider",
      "model": "image-model-v1",
      "catalog_version": "prices-2026-08-28",
      "catalog_digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "pricing_rule_id": "image-model-v1",
      "components": [{
        "unit": "image",
        "rate_numerator_minor": 4000001,
        "rate_denominator": 10000,
        "quantity": 1
      }],
      "exact_estimate_numerator": "4000001",
      "exact_estimate_denominator": "10000",
      "estimated_amount_minor": 401,
      "currency": "USD"
    },
    "artifact_reference": "artifact://hubu-logo.png",
    "created_at": "2026-07-20T12:05:00Z"
  }
}
```

## Transactional Finalization

Hubu captures one `settlement_started_at` value after parsing and authenticating
the request. Settle and release each obtain an immediate SQLite write lock,
check the claim against that timestamp, and atomically update:

- the executor claim to `settled` with a stable `settlement_id`, or `released`
- the spend authorization token to `used`, or `revoked`
- the claimed budget hold to `settled`, or `released`
- the immutable exact provider receipt and complete frozen pricing snapshot for
  settlement
- the checked scale-6 `budget_charge`, released remainder, and any
  human-confirmed overrun
- the budget balance from frozen to conservative cost consumed plus the unused
  remainder returned, or the full hold returned for release

This removes the internal race where token and claim state could commit before
the hold and balance. It also serializes settle against release so the first
terminal transaction wins. If any update fails, SQLite rolls all five changes
back. A claim that was active when the transaction began can complete even if
wall-clock time passes its lease during the transaction; a claim at or past
expiry when the transaction begins is rejected for reconciliation.

## Persistence Migration and V4 Compatibility

Each process upgrades only its own SQLite database and preserves its failure
domain. Fresh databases start with the canonical constrained µ schema. Existing
released µ profiles get one atomic rebuild, which copies authoritative amounts
and precise provider evidence unchanged while dropping legacy projections.
Failed validation rolls the rebuild back. Pre-µ profiles must first upgrade
through v0.2.4 or v0.2.5; this release rejects them before writes.

This removes the old cents-to-µ backfill chain from the steady-state code.
Historical scale-2 provider evidence and ledger metadata remain readable.

The migrations are idempotent: reopening an already upgraded database neither
rewrites a precise receipt nor changes retry identity. Existing settlement IDs,
claim IDs, Hubu operation keys, Gongbu execution IDs, and provider request IDs
remain stable. A migrated receipt therefore compares equal to the canonical
legacy request mapping and replays without another budget debit or provider
call.

The cents-only v4.3 request remains accepted by an upgraded Hubu, but new
clients should send the precise object. If a precise-capable Gongbu reaches an
older v4.3 Hubu that rejects the additive object, it must keep its exact receipt
and frozen snapshot and enter reconciliation; it must not retry the provider or
downgrade away the exact evidence. Upgrade the unified four-binary installation
before resolving that charge. Operators should take independent cold backups
of Hubu and Gongbu state before upgrade. Rolling back to binaries that know only
the old schema requires restoring the corresponding pre-upgrade backup rather
than pointing an old binary at an upgraded database.

## Expired Claims

Hubu does not automatically release a claimed hold when its lease expires. The
vendor may have completed work while the executor failed before settlement, so
automatic release could make billed work disappear from governed consumption.
An expired claim remains frozen and normal settle/release requests reject it as
requiring reconciliation. The authenticated owner can list only their expired,
still-claimed work:

```http
GET /spend/executor/reconciliation
```

After checking provider billing, a human chooses one terminal outcome. If the
vendor billed, the human settles the hold:

```http
POST /spend/executor/settle
```

```json
{
  "claim_id": "00000000-0000-4000-8000-000000000456",
  "provider_reference": "vendor-request-abc123",
  "evidence": "Provider usage export confirms the completed billed request.",
  "receipt": {
    "actual_vendor_cost": {
      "amount": 4000001,
      "scale": 6,
      "currency": "usd"
    },
    "provider_request_id": "vendor-request-abc123",
    "price_model_snapshot": {
      "schema_version": 2,
      "provider": "example-image-provider",
      "model": "image-model-v1",
      "catalog_version": "prices-2026-08-28",
      "catalog_digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "pricing_rule_id": "image-model-v1",
      "components": [{
        "unit": "image",
        "rate_numerator_minor": 4000001,
        "rate_denominator": 10000,
        "quantity": 1
      }],
      "exact_estimate_numerator": "4000001",
      "exact_estimate_denominator": "10000",
      "estimated_amount_minor": 401,
      "currency": "USD"
    },
    "artifact_reference": "artifact://hubu-logo.png"
  }
}
```

If the vendor did not bill, the human releases the hold with the same request
shape:

```http
POST /spend/executor/release
```

The existing settle/release endpoints therefore accept one of two exclusive
request shapes: the normal executor shape identified by `claim_id`, or the
human reconciliation shape with `claim_id`,
`provider_reference`, and `evidence`. Mixing the shapes is rejected. The
vendor-billed shape also requires the provider receipt; vendor-did-not-bill
rejects one. Reconciliation requires non-empty evidence fields, accepts only an
expired claim owned by the active user, and atomically updates the receipt,
claim, token, hold, and budget balance. A matching retry returns the stored
outcome; a retry with different evidence or receipt is rejected. Reconciliation
records the outcome, provider reference, evidence, resolving user, and
timestamp. Evidence must not contain vendor credentials or sensitive provider
payloads.

Human-confirmed billed reconciliation applies the same exact-cost validation
and checked ceiling conversion as normal settlement. Unlike an executor, the
human may confirm a legitimate vendor charge whose `budget_charge`
exceeds the authorization. Hubu then records and consumes the full conservative
charge, sets `released_amount` to zero, and records
`overrun_amount = budget_charge - authorized_max` in µ units. The budget
remaining balance may become negative; this is retrospective accounting for a
charge that already occurred, not new authorization. The budget is exhausted
and later reservations fail. For example, an exact USD 5.000001 charge against
a USD 5.00 maximum consumes 5,000,001µ and records a 1µ overrun.

Normal executor settlement never gains this authority. An executor overrun
must leave the hold claimed and route to human reconciliation with Gongbu's
exact provider-attempt cost, frozen snapshot, and evidence intact. Hubu accepts
that human resolution only after the claim lease expires.

Reconciliation is an owner action (v0.3.0). The request body decides the
class: an executor-shaped body stays on the executor route, and a
reconciliation-shaped body needs the owner credential and the owner's
confirmation of that reconciliation on the Mac. The retired
`X-Hubu-Reconciliation-Capability` header is ignored. An executor presenting its credential with a human
reconciliation body gets `executor_credential_invalid` before any prompt.
See [owner presence](owner-presence.md).

The CLI is the direct operator surface:

```sh
hubu spend claim --claim-id CLAIM_ID
hubu spend reconcile list
hubu spend reconcile billed --claim-id CLAIM_ID \
  --provider-reference VENDOR_REFERENCE \
  --evidence "Provider usage export confirms billing" \
  --actual-vendor-cost-amount 4000001 \
  --actual-vendor-cost-scale 6 \
  --currency USD \
  --provider-request-id VENDOR_REQUEST_ID \
  --price-model-snapshot-json "$FROZEN_PRICING_SNAPSHOT_JSON" \
  --artifact-reference artifact://hubu-logo.png
hubu spend reconcile not-billed --claim-id CLAIM_ID \
  --provider-reference VENDOR_REFERENCE \
  --evidence "Provider billing search found no charge"
```

MCP exposes the same lookup and queue as read-only tools. Its billed and
not-billed resolution tools are protected administrative tools: Hubu advertises
`prompt_before_call`, and the MCP adapter refuses them unless it is configured
to trust a client-side human approval gate. Even after that gate, the server
requires the owner's presence, so direct executor HTTP calls with only the
normal bearer are rejected.

## Safety Rules

- Executors must claim before irreversible work; validation alone is insufficient.
- Agent platforms must supply one stable operation key and reuse it for
  every authorization retry. Executors claim by `spend_auth_token_id`, settle
  or release by `claim_id`, and never send the operation key.
- Executors must settle after irreversible billable work succeeds.
- Settlement must report exact vendor cost, currency, scale, the complete
  frozen pricing snapshot, and immutable provider receipt metadata.
- Hubu converts exact provider cost to budget micro-units with one checked
  ceiling operation;
  normal executor settlement cannot exceed the authorized maximum.
- A confirmed normal overrun stays claimed for human reconciliation. A human
  billed resolution records and consumes the full conservative charge and its
  overrun rather than hiding part of a legitimate vendor bill.
- Executors must release only when no irreversible billable work occurred.
- Agents and executors may retry any stage after an ambiguous response; Hubu
  returns stored authorization record state for the same operation key (authorization) or
  token/claim (claim and finalization) and rejects changed spend scope.
- Executors must not resolve expired claims. A human must review provider
  billing and choose the reconciliation outcome.
- Executors never prompt the owner: send `X-Hubu-No-Prompt: 1`.
- Hubu never stores executor vendor secrets through this contract.
