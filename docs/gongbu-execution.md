# Gongbu execution plane

Gongbu turns a Hubu spend authorization into durable provider work and safe
artifacts. It runs as a separate process with its own database, credentials,
provider configuration, Temporal worker, artifacts, readiness, and recovery.

Hubu remains the control plane. Sharing a repository and product release does
not turn the boundary into an in-process call or authorize either component to
open the other's database.

## Responsibilities

Hubu owns:

- policy and budget decisions;
- spend authorization and expiry;
- executor claims, settlement, release, and reconciliation; and
- financial audit state.

Gongbu owns:

- operator-controlled provider targets and pricing;
- provider credentials and calls;
- durable execution, provider-attempt, and safe asynchronous-operation records;
- Temporal workflows and activities;
- exact integer cost calculation, frozen pricing snapshots, and settlement
  evidence;
- normalized artifacts; and
- execution recovery.

The components communicate over
[`hubu-spend-executor-v5`](spend-executor-contract.md).

## Admission and execution flow

The canonical caller submits a Hubu spend-authorization token, execution
intent, and an opaque `target_id` discovered from `GET /v2/execution-targets`
to `POST /v2/executions`. Gongbu resolves the internal target tuple from its
operator-approved catalog.

For a new execution, Gongbu then:

1. Derives the provider, adapter, model, execution scope, normalized provider
   input, and price from its operator-controlled catalog. Provider-specific
   billable dimensions and the matching selector-qualified pricing rule are
   frozen at this boundary.
2. Resolves Hubu's read-only authorization snapshot, which is authoritative for
   account and agent attribution.
3. Requires Hubu's authorization to be available, unexpired, and backed by a
   frozen hold equal to the authorized amount; that amount and currency to equal
   the catalog price; and Hubu's typed execution scope to equal the scope
   Gongbu derived for the target. The `POST /v2/executions` request carries
   only the schema version, `spend_auth_token_id`, input, input schema
   version, and target ID; any other field, including an amount, currency,
   scope, claim ID, or `operation_key`, is rejected. Account, agent, lease
   profile, and expiry come only from Hubu.
4. Persists the `Execution` aggregate and immutable Hubu authorization snapshot
   before scheduling work.
5. Starts the stable Temporal workflow
   `gongbu-execution-{execution_id}` on the `gongbu-executions` task queue.
6. Claims the Hubu authorization from the durable workflow, verifies the signed grant and records single use.
7. Creates exactly one `ProviderAttempt` before irreversible provider
   transmission.
8. For new asynchronous histories, uses Temporal's patch-protected
   `submit_provider` activity to submit once. After a successful FLUX submit,
   Gongbu checkpoints the safe provider request ID, operation ID, validated BFL
   polling host, and original absolute deadline in Gongbu SQLite before any
   long polling begins.
9. Uses `poll_provider_operation` to read that checkpoint and poll the existing
   operation. Activity or worker recovery performs status GETs for the same
   operation under the same deadline; it never sends a second generation POST.
   Before every poll or artifact fetch, Gongbu durably increments the matching
   provider-attempt counter; a failed counter write prevents the transport
   call. Synchronous adapters retain their existing one-activity behavior.
10. Normalizes artifacts and preserves exact provider cost, currency, decimal
   scale, and the complete frozen pricing snapshot.
11. Settles confirmed billable work, routes a cost above the authorized maximum
   to reconciliation with its evidence intact, or releases confirmed
   non-billable work.

Resolving authorization never claims it. Gongbu sends the frozen target and a
digest of the priced execution when claiming. It checks the
[signed grant](spend-executor-contract.md#signed-claim-grants) against the
startup key, run ID, time and saved admission snapshot before accessing a
provider secret for the execution. In its own SQLite database, Gongbu binds
each token to one execution and records submission once. Submission and any
download directly from the submission response require the original grant
to verify under the current key. Settlement and release use the stored claim
ID and the current executor credential.

The [managed live stack](operations/live-providers.md#ownership-and-credential-boundary)
requires an owner unlock at startup. Gongbu resolves provider references
from its in-memory vault after checking the grant. A locked vault or a
missing provider key stops the attempt before provider contact.

Preview APIs are optional UX and are
never authority for admission or price. Gongbu recomputes from its active
catalog immediately before persistence.

An exact replay is different: Gongbu first looks up a persisted execution by
the opaque spend-auth token ID, validates the immutable execution request, and
returns or reschedules that local record without resolving Hubu again. This
keeps replay available after the token has been claimed or settled. A changed
immutable request conflicts, and an ambiguous legacy token reference fails
closed.

Diagnostic admission failures remain HTTP 400 `invalid_request` errors and may
add one bounded `reason_code`/`fields` pair. `target_not_selectable` identifies
`target_id`; alternatively,
`pricing_selector_not_matched` identifies `input.image_size`. The field names
identify contract locations only: Gongbu never echoes their values. Other
validation failures retain the generic error without diagnostic fields.

For either allowlisted diagnostic, Gongbu emits one
`gongbu_admission_rejected` JSON event on the first occurrence of that route
version and reason in each process. The event contains the static
`create_execution` route, route version, HTTP status, error code, reason code,
and field names. It never copies a request body, value, identifier, target
value, raw error, or unknown diagnostic into that event.

## Recovery and reconciliation

Artifact availability and settlement are independent outcomes. Once a provider
returns a valid image, Gongbu validates and stages its bytes durably before
settlement. An expected reported cost that is absent or null uses the exact
immutable quote from the execution's pricing snapshot, with
`cost_basis: frozen_quote`; it never substitutes the authorization or budget
cap. The amount is a quote-based settlement, not a provider-confirmed bill.
Present but malformed cost data still requires reconciliation, while the image
remains available. Neither case creates another generation request.

Execution GET responses expose `artifact_outcome` and `settlement_outcome` when
known. A durable artifact can be viewed or saved while its financial outcome is
unresolved. The [save tool](unified-mcp.md#save-artifacts-into-a-project-folder)
labels such a receipt `pending_reconciliation` with null cost. Re-saving after
human reconciliation refreshes the same artifact's accounting metadata.


Execution identity (Gongbu's `hubu-decision:<decision_id>` operation identity),
its persisted account and agent snapshot,
provider-attempt identity, Hubu claim, and Temporal workflow ID remain stable
across recovery. New asynchronous workflow histories cross a Temporal patch
before running `submit_provider` and then `poll_provider_operation`; histories
that predate the patch retain their deterministic synchronous activity path.
Same-run recovery on the new path reuses the same `ProviderAttempt` and safe
SQLite operation checkpoint instead of creating a second provider call or
financial mutation.

A failure proven to occur before transmission remains non-billable and may
release the authorization. Once submission may have crossed the provider
boundary, Gongbu must establish the operation checkpoint before it can safely
continue. An interruption immediately before that checkpoint is ambiguous even
if the generation POST may have succeeded, so Gongbu records compact safe
reconciliation evidence and neither resubmits nor releases the claim. An
interruption after the checkpoint can resume [read-only polling and downloads](spend-executor-contract.md#read-only-recovery-of-a-submitted-operation)
for that same job, even after a paired restart or submission grant expiry.
Hubu must sign a fresh inspection under the current key for an active claim.
Gongbu checks the proof against the original grant and the persisted operation
before resolving the key and again before every poll and download. This proof
cannot authorize a new submission or extend the original absolute deadline.
An expired lease or reconciled claim blocks further provider contact.

An ambiguous provider or settlement outcome becomes
`reconciliation_required`. Gongbu does not blindly retry the provider call or
release Hubu's hold merely because a response was lost. Gongbu claims with
the execution's persisted Hubu authorization token and settles or releases by
the Hubu `claim_id`, following the v5 executor request identity rules in the
[spend executor contract](spend-executor-contract.md), including replaying the identical claim to recover a lost `claim_id`.
Gongbu never receives or sends Hubu's private operation key: it identifies each
new execution by Hubu's `decision_id` (`hubu-decision:<id>`), which also seeds
the vendor idempotency key. Executions persisted before v4.4 keep the identity
they were created with. With the persisted provider receipt, finalization
remains idempotent under repeated delivery.

The same rule applies when an exact vendor charge rounds conservatively above
the authorization. Gongbu persists the exact integer amount, scale, currency,
provider identifiers, and full frozen pricing snapshot before finalization,
and on Hubu's normal-settlement rejection routes the execution to
reconciliation with that evidence intact instead of repeating provider work or
discarding the legitimate bill. The human resolution path is defined in
[expired claims](spend-executor-contract.md#expired-claims).

## When Gongbu refuses provider work

Gongbu verifies the submission grant or the fresh read-only inspection before
resolving the provider key. The pack engines check the corresponding authority
again immediately before each submission, poll and artifact download.
A cached readiness result or a previous successful claim check cannot authorize
a later call. A request already sent may still finish and incur a charge.

| Condition | Result |
| --- | --- |
| Hubu stops answering during admission | New `POST /v2/executions` requests receive HTTP 503 with `error.code` set to `hubu_unavailable`. |
| Hubu stops answering during validation, claim or claim inspection | `hubu_unavailable` stops the workflow. A possibly delivered claim enters `reconciliation_required`. |
| A worker still has the previous executor credential | `executor_credential_invalid` blocks access. Restart both services together. |
| The grant fails verification | `authorization_signature_invalid`, `authorization_expired`, `authorization_mismatch` or `authorization_replayed` identifies the check that failed. |
| Secret resolution reports a locked vault or missing reference | `vault_locked` or `provider_key_missing` prevents submission. A proven pre-send failure can release the hold. A submitted attempt requires reconciliation. |

Gongbu logs `gongbu_governance_refusal` with a fixed `error_code`. The unified
MCP reports the code with instructions to tell the owner and avoid retrying
another way. Keep the operation handle for status checks. During an outage,
restart the services together so they share the new stack credentials.

On transport failure Gongbu retries the identical resolve, validate, claim,
claim inspection or settle request once after 50 ms. Admission allows one
second per attempt and the other requests allow ten. HTTP errors and invalid
grants receive no transport retry. If Hubu cannot settle a bill, Gongbu keeps
the durable receipt unsettled. Reconciliation can replay that receipt using
the current executor credential. There is no second generation request.
A claimed hold stays frozen until a safe release, settlement or owner
reconciliation. Stopping Gongbu leaves Hubu's reservations intact.

The [outage regression and EP03](../break-hubu/gongbu/README.md#service-outage-regression)
check both service failures and count requests in the mock provider log. The
vault refusal tests inject secret-provider errors. They do not test unlocking
a real vault.

## Execution timing

Execution responses include an additive, agent-safe `timing` projection. Gongbu
derives `execution_total_ms` from its durable execution boundaries and
`provider_interaction_ms` from the provider-attempt transmission and completion
boundaries that it owns. When both are available, `non_provider_ms` is their
checked difference. A missing, malformed, or non-monotonic boundary produces a
null duration instead of an estimate.

The projection contains elapsed durations only. It does not expose raw
provider-attempt identifiers or timestamps, and callers must not infer provider
time from how long an external observer sees the execution in `executing`.

Execution responses also expose
`provider_transport: { schema_version: 1, poll_count,
artifact_fetch_count }`. The counters are cumulative, restart-durable entries
into Gongbu-owned transport boundaries, not router polling estimates. A
pretransmission or terminal attempt cannot advance them.

## Provider targets, discovery, and pricing

Provider availability is an operator decision; selection among the available
targets is a per-request caller decision. `GET /v2/execution-targets` projects
only active, execution-enabled targets with an opaque stable `target_id`, safe
provider/model labels, the Hubu authorization scope, supported image-size
selectors, and exact configured price components. A pack target that certifies
sizes by parameter combination, such as aspect ratio, also lists
`output_sizes`; one priced per megapixel also lists its `megapixels` rounding
rule, so the caller can compute the exact estimate. An image-edit target
(`workload_type: "image_edit"`, scope capability `capability:image:edit`) lists
`input_images`: the input parameter that takes artifact IDs and how many it
accepts. An edit target that prices its input images by size also lists
`input_megapixels`: the megapixels one input image freezes
(`single_image_ceiling`) and each of several freezes
(`per_image_when_several`). It never returns adapter
settings, credential references, endpoints, headers, configuration revisions,
or configuration digests.

The ID is stable across credential, endpoint, and provider-configuration
revision rotation for the same internal target key. A changed model or adapter
is a different logical target and therefore receives a new ID. Public callers
select only that ID and runtime inputs such as `image_size`; internal immutable
target keys remain persisted for durable replay.

`POST /v1/executions` is retired. The v1 GET execution, status, artifact, and
redaction-attestation routes remain observation surfaces.

A production target binds:

- workload type;
- provider, adapter, and model;
- typed execution scope;
- credential reference;
- pricing model and currency;
- maximum authorized spend; and
- whether live provider execution is explicitly enabled.

Agents cannot register or synthesize targets through discovery or execution.
Admission fails closed when target selection is unknown or ambiguous, price or
scope differs from Hubu authorization, a required credential is unavailable,
or the live-spend gate is incomplete.

Pricing and provider amounts never pass through floating point. Gongbu keeps
the exact rational catalog calculation and any exact provider-reported decimal
as checked integers. It quotes, authorizes and settles in micro-units (10⁻⁶ of
the currency), the same units Hubu charges: a catalog rate of 4.5 cents freezes
an estimate of exactly 0.045 (`estimated_units: 45000` in a schema 3 pricing
snapshot), never a rounded 5 cents. Only a price finer than a micro-unit
rounds up, once, at the aggregate. Hubu's per-operation conversion of the
exact provider cost to budget micro-units is defined in
[precise external cost and budget conversion](spend-executor-contract.md#precise-external-cost-and-budget-conversion).

Admission requires Hubu's exact authorization to be the frozen estimate, or,
for callers that still authorize whole cents, that estimate rounded up to a
cent (0.045 or 0.05 for a 4.5-cent image). Any other amount is refused before a
claim. Gongbu claims with contract `hubu-spend-executor-v5` and the exact
amount, and settlement never exceeds the exact estimate or the authorization,
so a whole-cent authorization releases its remainder.

Provider credentials belong to Gongbu's runtime identity. They are never
accepted in execution requests, stored in repository records, included in
fixtures, returned by APIs, written to Temporal payloads, or emitted in logs and
errors.

Provider-specific behavior is owned by the provider contract pages. The
[FLUX.2 provider contract](operations/flux-provider-contract.md) covers the
managed `hubu.flux-2-pro.text-to-image/v1` target, certified output dimensions,
settled cost units, asynchronous transport and artifact delivery, and the
managed-FLUX `GET /v1/executions/{id}/redaction-attestation` endpoint; the
[Gemini provider contract](operations/gemini-provider-contract.md) covers the
synchronous Gemini Developer API targets.

## Temporal ownership

`gongbu-server` always owns its Temporal worker. It supports two service modes:

- `managed_local`: Gongbu starts and stops one pinned local Temporal child and
  retains its data across ordinary restart.
- external: Gongbu connects to an independently operated Temporal service and
  never assumes lifecycle authority over it.

Gongbu readiness requires the selected Temporal service and a polling worker.
Losing either closes new execution admission while preserving inspection and
recovery state.

The patch-protected provider activities exchange only the `execution_id` and a
small phase enum through Temporal. Durable normalized input, provider-attempt
identity, and the asynchronous operation checkpoint remain in Gongbu SQLite;
activities reload them at execution time. The checkpoint allowlists only the
safe request ID, operation ID, validated polling hostname, and original
absolute deadline. Credentials, raw provider bodies, complete polling URLs,
signed artifact URLs, and storage paths have no representation in Temporal
payloads or the operation checkpoint. Activities resolve credentials and
reconstruct provider requests at execution time.

## Artifacts

Providers never choose final storage keys or write directly into the configured
artifact root. All bytes pass through Gongbu's normalized artifact service,
which validates supported media, computes stable metadata and hashes, and
persists storage-neutral artifact identities.

API and MCP responses expose safe artifact IDs, media type, size, and digest.
They never expose an absolute filesystem path or internal storage key.

### Editing an image

An image-edit target takes input images by artifact ID, never as bytes or
URLs. An agent generates a draft, then sends a governed edit whose
`input_images` names the draft's artifact ID:

```json
{
  "prompt": "Make the background blue",
  "image_size": "1k",
  "input_images": ["0f5c2a64-3f0e-4c9b-9a51-2b7d1c4e8a10"]
}
```

Each ID must name an image that an earlier execution of the same account
delivered. Admission rejects any other ID with reason code
`input_artifact_unavailable` on `input.input_images`, before any spend is
reserved. Preflight loads every input image again before the claim, and the
engine reads the verified bytes, checks their recorded digest, and sends them
in the provider's declared shape. An image that can't be loaded releases the
claim before anything is transmitted.

### Reference images

An edit can also send the operator's own images, such as a mascot, without
generating them first. The operator names one folder of them in the server
configuration (`reference_images.root`, or
[`gongbu.reference_images_root`](configuration/local-stack/v1/stack-toml.md#gongbureference_images_root)
in a managed stack). Gongbu only reads that folder. It never copies a reference
image into the artifact store, which holds only governed outputs, and an
import has no receipt, charge, or execution of its own.

`GET /v1/reference-images` (MCP `gongbu_list_reference_images`) lists the valid
PNG and JPEG images in the folder, up to four levels deep and 500 images. Each
entry has its relative `name`, `sha256`, `media_type`, `size_bytes`, `width`,
`height` and the `reference` token an edit sends:

```json
{
  "prompt": "Put the mascot in the draft's corner",
  "image_size": "1k",
  "input_images": [
    "reference:hubu mascot.png@sha256:4a5b…99",
    "0f5c2a64-3f0e-4c9b-9a51-2b7d1c4e8a10"
  ]
}
```

The token pins the file's digest, and the digest is part of the approved,
hashed input. Admission reads the file and checks the digest, the image type,
size, dimensions and content; preflight checks them again before the claim,
and the engine reads and checks the file once more before sending. A file that
changed, moved, or left the folder (including through a link) is refused with
`input_artifact_unavailable` on `input.input_images`, and nothing is sent. Hidden
names, absolute paths and `..` are never accepted, and a reference's local path
is never sent to a provider or put in a receipt.

Reference images count toward the target's input-image limit and price like any
other input image. The folder is the operator's: every account on the
installation can use it. Gongbu must run on the machine that holds the folder.

The edit is its own governed operation with its own approval and ledger entry,
priced from its own contract: the output image plus each input image where the
provider charges for reading it. A provider that bills input images by size,
such as [FLUX.2](operations/flux-provider-contract.md#flux-image-editing),
holds its ceiling for a single input image and settles the provider's reported
cost. Its Hubu scope capability is
`capability:image:edit`, so a policy can allow generation without allowing
edits.

## Service surface

The persistent server exposes:

- liveness, readiness, and version metadata;
- versioned execution creation and inspection;
- artifact listing and retrieval; and
- authenticated operator diagnostics.

Agents normally reach this surface through
[`hubu-unified-mcp`](unified-mcp.md). The router forwards Gongbu calls using
only the Gongbu endpoint and installation-scoped bearer credential. The
capability carries no account or agent claim. One installation caller can
retrieve known executions and their artifacts across the owner's agents, but
there is no owner-wide browse/list promise: access remains by known execution
or artifact ID. This local trust model does not provide strong multi-user or
per-agent isolation.

For local startup, shutdown, backup, and troubleshooting, use
[Gongbu server operations](operations/gongbu-server.md). For deterministic
execution use the [sandbox](operations/gongbu-sandbox.md); for billable targets,
use the shared [live provider operations](operations/live-providers.md) guide.

The implementation lives in [`crates/gongbu-api`](../crates/gongbu-api).

Fresh Gongbu databases use the constrained micro-unit schema directly
([`0001_execution_core.sql`](../crates/gongbu-api/migrations/0001_execution_core.sql)).
Existing µ profiles from v0.2.4 or v0.2.5 get one atomic table rebuild that
copies `authorized_units`, `amount_units`, `settlement_units` and exact provider
evidence unchanged, drops the old `*_minor` projections, and adds constraints.
Subsequent opens skip the rebuild. Pre-µ profiles must first upgrade through a
µ release; they are rejected before schema writes. Hubu and Gongbu upgrade
only their own databases, keeping separate failure domains. See
[persistence migration and v4 compatibility](spend-executor-contract.md#persistence-migration-and-v4-compatibility).
