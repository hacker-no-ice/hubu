# Live provider operations

This is the external operator entry point for billable Gongbu provider work.
Hubu currently ships live provider contracts for the Gemini Developer API
(Flash Lite Image, Flash Image, Nano Banana 2.1 and Pro Image), FLUX.2 and
FLUX 3. All use the
same governance,
credential, pricing, spend, retry, reconciliation, artifact, and qualification
boundaries described here. This page owns that shared operational procedure.
Field definitions live in the
[`providers.toml` reference](../configuration/local-stack/v1/providers-toml.md),
and provider-specific behavior lives in the
[Gemini](gemini-provider-contract.md) and [FLUX.2](flux-provider-contract.md)
contract pages; the provider sections below summarize them and add the
provider-specific qualification steps.

Begin with the [complete Gemini + FLUX profile](../configuration/local-stack/v1/examples.md#live-gemini-developer-api-and-flux2)
for the copyable `credentials.toml` and `providers.toml`, vault reference
mapping, frozen targets and pricing, and doctor-based validation flow.

Live provider execution can incur charges. Ordinary tests, demos, CI, catalog
inspection, doctor, render, and production validation must remain non-billable
and must not contact a provider.

| Integration | Gongbu identity | Provider-specific behavior |
| --- | --- | --- |
| Gemini Developer API | `google` / `gemini_developer_image` through the Lite and non-Lite Gemini 3.1 Flash Image contracts | AI Studio API key, synchronous inline response; Lite is 1K-only, non-Lite supports 1K/2K/4K |
| Gemini 3 Pro Image | `google` / `gemini_developer_image` / `gemini-3-pro-image` through [`hubu.gemini-3-pro-image.text-to-image/v1`](gemini-provider-contract.md#v2-contracts-aspect-ratios-and-gemini-3-pro-image) and its image-edit contract, bound only when the operator names them; Lite and Flash `/v2` add aspect ratios | Same transport; 1K/2K/4K at ten aspect ratios, 13.4¢ per 1K/2K and 24¢ per 4K image, text and thinking tokens unpriced |
| Gemini Nano Banana 2.1 | `google` / `gemini_developer_image` / `gemini-nano-banana-2.1` through `hubu.gemini-nano-banana-2.1.text-to-image/v1` and its image-edit contract, bound only when the operator names them | Same transport and ratios; 3.36¢, 5.04¢ and 11.3¢ per 1K, 2K and 4K image |
| FLUX.2 Pro | `flux` / `flux2_api` through `hubu.flux-2-pro.text-to-image/v1`, or `/v2` for aspect ratios and per-megapixel pricing | Managed target and prices, asynchronous submit and polling, BFL artifact delivery and durable resume |
| FLUX editing | `flux` / `flux2_api` through [`hubu.flux-2-pro`, `hubu.flux-2-max`, `hubu.flux-2-flex`, `hubu.flux-2-klein-9b`, `hubu.flux-2-klein-4b`, `hubu.flux-3-image` and `hubu.flux-3-image-klein` `.image-edit/v1`](flux-provider-contract.md#flux-image-editing), each bound only when the operator names it | 1 to 4 input images by artifact ID, on each model's own endpoint and credential: FLUX.2 in BFL's numbered fields at its output rates plus its per-input-megapixel rate, FLUX 3 in an `images` array at its tier price (references included); settled from BFL's reported credits |
| FLUX.2 [klein] 4B / 9B, [flex], [max] | `flux` / `flux2_api` through [`hubu.flux-2-klein-4b`, `hubu.flux-2-klein-9b`, `hubu.flux-2-flex` and `hubu.flux-2-max` `.text-to-image/v1`](flux-provider-contract.md#flux2-klein-flex-and-max-contracts) | Each model its own target and endpoint, priced per megapixel at its own BFL rates with the FLUX.2 [pro] v2 sizes; Flex alone takes steps and guidance |
| FLUX 3 Image | `flux` / `flux2_api` through [`hubu.flux-3-image.text-to-image/v1`](flux-provider-contract.md#flux-3-image-contract), or [`/v2`](flux-provider-contract.md#flux-3-image-contract-v2-768sq-and-15k-tiers) for the 768sq and 1.5K tiers | Tier-priced at any aspect ratio, web-search grounding off, same BFL polling and delivery |
| FLUX 3 Image Klein | `flux` / `flux2_api` through [`hubu.flux-3-image-klein.text-to-image/v1`](flux-provider-contract.md#flux-3-image-klein-contract) | Its own target beside FLUX 3 Image; tier-priced 768sq/1K/1.5K/2K at any aspect ratio, no grounding field, same BFL polling and delivery |

Other adapter IDs can remain available for operator-managed configurations,
but they are not additional supported integrations in this guide.

## Ownership and credential boundary

Hubu owns registration, policy, authorization, budget holds, approval, and
settlement. Gongbu owns provider configuration, credentials, requests,
provider-attempt evidence, Temporal recovery, receipts, and artifacts. Their
processes, databases, credentials, artifacts, and failure domains remain
separate even in one managed local stack.

The managed live stack stores provider keys in an encrypted vault in the
profile at `state/vault/provider-keys.v1`. Only the owner enters keys at a
private terminal. The `service` and `account` in each `credentials.toml`
reference identify an entry in that vault. Never put a key or passphrase in a
command, environment variable, config file, log, support message or chat.

### Install a protected live stack

New macOS vaults use Touch ID by default. Use a passphrase vault if this
Mac lacks an enrolled Touch ID device or if you need a portable vault.
Keep existing deployments on a qualified build until the upgrade has
been verified. Sandbox profiles do not need this installation.

1. Stop the stack. Use the [exact source installer](releases.md#install-an-exact-release-from-source-macos)
   as the logged-in owner. Check all four binaries against the reviewed build.
   Set `bin` below to that staging directory. Use a separate live profile with
   the provider aliases and bindings filled in. Live profiles use the final
   paths under `/Library/Hubu/bin` on macOS. For managed Temporal, review
   the configured CLI and its location separately. It remains an operator-
   supplied dependency outside this installation.
2. Stage the stopped profile with the new launcher. This selects the generation
   in the profile. Review its five JSON files, including provider destinations,
   prices, spend ceiling, paths and credential references. Compare the hashes
   printed by the installer against the reviewed files. Recheck them at install
   time. Ad hoc signatures alone do not authenticate a build.
3. From the reviewed checkout, run the installer as the owner. Only the fixed
   copy step uses sudo. It places all four binaries and the selected generation
   under `/Library/Hubu`. The bin directory is shared by live profiles, so
   stop every affected stack and keep their release versions aligned.

```sh
profile=/absolute/path/to/hubu-live
bin=/absolute/path/to/staged/bin
"$bin/hubu" stack render --stage-live --profile "$profile"
python3 -I scripts/install-managed-stack.py --profile "$profile" --bin-dir "$bin" --check
python3 -I scripts/install-managed-stack.py --profile "$profile" --bin-dir "$bin"
```

### Add or import keys

Use the protected launcher from now on. Substitute an alias from your own
profile. Approve the Touch ID prompt naming `hubu provider-key` only when
you initiated the operation. Enter the key at the hidden terminal prompt.
Repeat the set command for each distinct provider reference.

```sh
launcher=/Library/Hubu/bin/hubu
"$launcher" provider-key set bfl_flux2_pro --profile "$profile"
"$launcher" doctor --profile "$profile"
"$launcher" stack start --profile "$profile"
```

For an existing macOS profile, use
`"$launcher" provider-key import --profile "$profile"` in place
of the first set command. This one-time operation reads the configured
Keychain items. Verify the references, delete the old items yourself and
rotate keys that were readable without a prompt. Remove other copies from
shell startup files and provider tools. Review the exposure warnings in
doctor. A clean report cannot prove that no copies exist.

A Touch ID vault depends on this Mac and its current biometric enrollment.
Keep the opaque `state/vault/provider-keys.v1.enclave` file with the vault.
Changing enrolled fingerprints or replacing the Mac can make it unusable.
Plan for provider key replacement before making either change.

To choose a passphrase vault, add `--passphrase` to the **first** set or
import command. Enter a strong, unique passphrase at the hidden prompts.
Subsequent operations use the saved method. A failed Touch ID unlock
cannot be retried with a passphrase.

The owner must unlock at each live start. Approve a Touch ID prompt naming
`hubu stack start` only immediately after running that command yourself.
Gongbu performs the unlock. For a passphrase vault the launcher instead
asks for the passphrase and sends it to Gongbu through the startup pipe.
A cancellation, locked vault or missing entry prevents provider use.

For a configuration change, repeat staging, review
and installation before restarting. For key rotation, first finish submitted
work or reconcile ambiguous attempts. Stop the stack and use `provider-key set`
on the existing alias. Keep its coordinates stable so a frozen target remains
identifiable. Never repeat a provider call to test recovery.

## Configure governance, pricing, and spend

Use `mode = "live"` only after the topology is healthy in sandbox mode. Every
live profile requires the following; each field is defined in the
[`providers.toml` reference](../configuration/local-stack/v1/providers-toml.md):

- one exact active, execution-enabled provider target or provider contract;
- an opaque credential reference;
- immutable target and catalog version labels;
- schema-v2 pricing with exactly one matching rule for every enabled request
  selector and every billable component;
- a positive `maximum_spend_minor` no greater than the operator-approved local
  ceiling; and
- the literal `I_ACKNOWLEDGE_LIVE_PROVIDER_SPEND` acknowledgement.

The profile ceiling is an operational upper boundary, not a replacement for
Hubu policy, budget, or per-request human approval. Verify the selected model,
availability, billing units, and current account price against authoritative
provider documentation before activation. Documentation prices and examples
are versioned structure or frozen evidence, never timeless current prices.

After the [protected installation](#install-a-protected-live-stack), inspect
`hubu stack catalog --json` and `hubu stack doctor --json` for the selected
profile. Both checks are non-billable.

## Submission, retry, and reconciliation

Each approved operation creates at most one billable generation submission.
Set provider mutation retries to zero and do not configure fallback. A timeout,
lost response, worker interruption, or ambiguous transport error does not prove
that the provider rejected or did not bill the request.

- A failure proven to precede transmission may release the Hubu claim.
- A durably recorded asynchronous provider operation may resume read-only
  polling for that same operation under its original deadline.
- If transmission may have happened without a durable operation checkpoint,
  preserve the execution and claim for reconciliation. Do not submit another
  operation, mint a replacement operation key, or release the claim.
- Settle only from the exact frozen pricing snapshot and durable provider
  evidence. Over-limit or inconsistent cost remains reconciliation-required.

Provider idempotency is usable only when the selected provider documents the
semantics and Gongbu's adapter contract supports them. It never authorizes a
blind retry of an ambiguous mutation.

## Artifact boundary

Create and validate every operator-owned output directory or file parent before
provider transmission. Gongbu accepts only the artifact media types, dimensions,
and HTTPS hosts allowed by the selected adapter contract. Provider credentials
are sent only to the provider API transport and never to an artifact download
host. Gongbu stores normalized artifacts under its own artifact root and exposes
them through authenticated execution-bound reads; Hubu stores no artifact bytes.

Inspect content type, dimensions, digest, and the persisted receipt before
settlement or qualification. Never treat a provider URL, signed URL, local
storage path, or raw provider body as safe public evidence.

## Readiness and live qualification

The sanitized provider catalog reports independent facts:

- `configured`: source validation resolved the exact provider contract;
- `credential_reference_present`: the process reports reference readiness.
  Confirm key availability with the unlocked service. A reference alone
  cannot prove that the provider accepts the key.
- `production_validated`: the rendered target, versioned policies, and frozen
  pricing rules passed Gongbu's production validator;
- `live_qualified` and `live_qualification`: whether a live qualification was
  performed.

Catalog, doctor, render, and production validation make no provider call and
cannot establish live qualification. The running Gongbu service exposes the
same sanitized schema-v1 projection through authenticated
`GET /v1/provider-catalog` for operators. Agents use
`gongbu_list_execution_targets` for selectable targets and pricing. Neither
surface exposes vault coordinates or secret values.

Ignored live tests are focused operator tools, not ordinary test-suite steps.
Run one only with explicit human authorization, an exact confirmation string,
a strict minor-unit ceiling, current pricing, a minimal prompt, and an
operator-owned output path. Never run live provider tests in CI.

## Gemini Developer API

The [Gemini provider contract](gemini-provider-contract.md) owns the frozen
Lite and non-Lite models, resolution-specific prices, API-key transport,
synchronous response, and recovery policy. The focused live test writes one
validated image to an absolute operator-owned path and refuses to overwrite an
existing file.

After completing the shared checks above, an explicitly authorized operator can
run the single ignored test with absolute paths:

```sh
GONGBU_PROVIDER_CONFIG=/absolute/path/provider-targets.json \
GONGBU_PRICING_CATALOG=/absolute/path/pricing.json \
GONGBU_LIVE_GEMINI_DEVELOPER_MODEL=gemini-3.1-flash-image \
GONGBU_LIVE_GEMINI_DEVELOPER_MAX_MINOR=OPERATOR_CEILING \
GONGBU_LIVE_GEMINI_DEVELOPER_IMAGE_SIZE=4k \
GONGBU_LIVE_GEMINI_DEVELOPER_CONFIRM=I_ACCEPT_GOOGLE_CHARGES \
GONGBU_LIVE_GEMINI_DEVELOPER_PROMPT='Draw one small blue circle on white.' \
GONGBU_LIVE_GEMINI_DEVELOPER_OUTPUT=/absolute/path/gemini-live-output.png \
cargo test -p gongbu-api \
  provider::verified_packs::tests::live_gemini_pack_e2e_requires_explicit_spend_guard \
  -- --ignored --exact
```

`IMAGE_SIZE` is required; choose one the selected model supports (the Lite
model is `1k`-only). Set `GONGBU_LIVE_GEMINI_DEVELOPER_MODEL=gemini-3-pro-image`
for Pro, with a ceiling of at least 14 cents at 1K or 2K and 24 at 4K. For a
v2 target, `GONGBU_LIVE_GEMINI_DEVELOPER_ASPECT_RATIO` (default `1:1`) picks
the ratio, and the test fails if Google returns any size other than the
certified one; it still writes the image first. The provider target config must name the shipped Gemini
pack, so render the stack from the current contracts first. A synchronous timeout or ambiguous response has no pollable Gongbu
checkpoint, so reconcile rather than rerun.

## FLUX.2 Pro

The [FLUX.2 provider contract](flux-provider-contract.md) owns the managed
`hubu.flux-2-pro.text-to-image/v1` target: BFL authentication, certified
dimensions, dated rational prices, settled-cost conversion, zero generation
retries, no fallback, asynchronous submit-and-poll transport, delivery-host
policy, activation, and durable recovery. The operator supplies only an opaque
vault credential alias and the two explicit spend choices.

FLUX submission is asynchronous: Gongbu sends one generation POST, checkpoints
the operation, and performs bounded read-only polling; restart resumes that same
operation and never submits a replacement generation. The shipped contract is
production-validated but not live-qualified; its catalog reports
`live_qualified = false` and `live_qualification = "not_performed"`. Ordinary
demos and CI remain fixture-only. Its opt-in live canary is described in the
contract's [live canary](flux-provider-contract.md#live-canary-and-acceptance-fixture)
section.
