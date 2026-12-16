# CLI administration reference

For bugs, ideas, billing or sensitive reports, use [Send feedback](feedback.md).
`hubu feedback` and the unified `hubu_feedback_guidance` /
`hubu_prepare_feedback` tools prepare local previews without sending reports.


Use the `hubu` CLI when you prefer to keep human administration in a terminal,
or to independently verify changes proposed and applied through MCP. With a
selected, running stack profile, these commands automatically use that
profile's authenticated client handoff. Run `hubu <command> --help` for the
exact syntax supported by your installed release.

To do the same administration in a browser, run `hubu ui` and see the
[admin web UI guide](admin-ui.md).

## Confirm owner actions

Hubu asks the owner to confirm each action on the Mac running `hubu-server`.
This applies to registering the human owner, applying policies, creating or
updating budgets, setting a spending target, renaming agents, approving spends,
and reconciling claims. The CLI prints
`Waiting for the owner to confirm on this Mac…` while the request is open.
A refusal, timeout, or unavailable dialog exits with status 3 and the server
error code. Budget updates still ask for owner confirmation when run with
`--yes`.

Denying a spend and revoking a budget or spending target require the owner
credential and take effect without a dialog. Agent reads, plain `hubu watch` and spend use the agent's own credential file.
For a selected profile, the CLI finds the default Codex MCP entry that matches
both its endpoint and its operation registry. For another role, a Claude Code
agent or a manual connection, set `HUBU_AGENT_CREDENTIAL_FILE` to that agent's
private file, such as `~/.claude/hubu/<owner>/hubu-<role>/agent.token`.
Gallery and artifact reads use the same selection. The CLI opens a session for
each agent spend command and closes it after the request.

Budget version history and `hubu watch --owner` use the owner credential.
For manual owner commands use `HUBU_AUTH_TOKEN_FILE` or `HUBU_AUTH_TOKEN`.
The old
approval and reconciliation token options and environment variables are
ignored with a deprecation warning in v0.3.0.

## Register the owner and agents

The stack creates a default owner, `hubu-user`, when it starts, so you can
register agents straight away. The agent command prints the public `agent_id`
used by policy and budget assignment and the `account_id` used by governed spend
requests.

```sh
hubu protocol agent-registration
hubu register agent --name image-researcher --version local-dev
hubu register agent --name image-designer --version local-dev

hubu agent list
```

To use a named owner instead of the default, run `hubu register human` once,
before registering agents:

```sh
hubu register human --username alice-example --display-name "Alice Example"
```

It creates the owner and makes it the active owner. An agent stays with the
owner it was registered under, so agents registered earlier remain with
`hubu-user`.

Agent names are unique per owner, ignoring case and surrounding spaces.
`hubu register agent` with a new identity under an existing agent's name fails
and names that agent's `agt_...` ID; choose a different `--name` or rename the
existing agent. Repeating a registration with the same identity reuses the
existing records.

Registration guidance, derived fields, fingerprints, and record reuse are
documented in [Agent registration](agent-registration.md).

## Rename an agent

Fix an agent's owner-facing name while keeping its `agt_...` ID. Budgets,
policy assignments, the account, and ledger history stay attached. The
owner confirms the rename in the Hubu dialog.

```sh
hubu agent rename --agent-id agt_EXACT_AGENT_ID --name research-agent --reason "fix typo"
hubu agent history --agent-id agt_EXACT_AGENT_ID
```

`hubu agent history` shows each revision (old -> new values, actor, time,
reason) and the identity fingerprints that resolve to the agent. Clients still
registering under a previous name resolve to the same agent and receive a
warning naming the current name. A rename to a name another agent uses or
previously used is rejected. See
[Renaming an agent](agent-registration.md#renaming-an-agent).

## Confirm, revoke, or rotate an agent's credential

An agent started by `hubu init <harness> --agent <role>` registers itself on
its MCP server's first start and waits for you. It cannot spend until you
confirm it. Each command below is one owner action behind one dialog.

```sh
hubu agent list                                  # CREDENTIAL shows pending, active, revoked or expired
hubu agent confirm --pending                     # every agent waiting, one dialog
hubu agent confirm --agent-id agt_EXACT_AGENT_ID
hubu agent revoke --agent-id agt_EXACT_AGENT_ID
hubu agent rotate --agent-id agt_EXACT_AGENT_ID  # [--credential-file PATH]
```

Revoke refuses the credential on its next request; budget, ledger and ids
stay. To bring a revoked agent back, delete its credential file and restart
its MCP server: it registers again under the same agent and waits for
`hubu agent confirm` (run `hubu init <harness> --agent <role>` first if that
registration is refused). Rotate needs an active credential. Rotate mints a new credential, has Hubu activate it and revoke the old
one, and only then writes it into the agent's credential file, by default the
file `hubu init` set up for that harness and role (for a Codex agent set up
without `--agent`, the shared `hubu` entry's file). One rotation of a file runs
at a time; a second is refused until the first finishes. It also recovers a
lost file. Restart the agent's MCP server afterwards. The Agents page in the portal
lists agents waiting for confirmation and can confirm and revoke, but not
rotate, because it cannot write the agent's file. See
[Per-agent credentials](agent-registration.md#per-agent-credentials).

An agent from before v0.3.1 moves the same way: rerun `hubu init <harness>` for
it, start the harness, then `hubu agent confirm --pending`. It keeps its id and
budget, and the dialog calls it "existing". `hubu stack doctor` lists agents
still waiting, agents without a credential of their own, and harness configs
that still use the shared credential. See
[Moving existing agents](agent-registration.md#moving-existing-agents-off-the-shared-credential).

## Draft, validate, and apply a policy

Create or edit a YAML policy, validate it locally, and review its assignment
scope before applying it. Omitting `--agent-id` assigns the policy as the
user default; supplying an exact `agt_...` ID creates an override for only that
agent.

```sh
hubu policy new-template --path policies/image-generation.yaml
hubu policy validate --path policies/image-generation.yaml

# Assign as the user default after reviewing the validated YAML.
hubu policy apply \
  --path policies/image-generation.yaml \
  --name "Image generation guardrails"

# Or assign an override to one exact agent.
hubu policy apply \
  --path policies/image-generation.yaml \
  --name "Image researcher override" \
  --agent-id agt_EXACT_AGENT_ID

hubu policy list
hubu policy show --agent-id agt_EXACT_AGENT_ID
```

Use the [Hubu Policy Authoring skill](../skills/hubu-policy-authoring/SKILL.md)
to translate operator intent into reviewable YAML. See the
[Policy engine](policy-engine.md) for evaluation and revision semantics.

## Create and inspect budgets

Budgets are cumulative limits for exact agents. `--amount` is an exact decimal
with up to 6 decimal places (`10`, `0.50`, `0.005`), and `--currency` is `usd`
(default) or `usdc`. Budgets are per currency: spend only counts against a
budget in its own currency. Hubu prints the resulting public budget ID and
active period.

```sh
hubu budget create --agent-id agt_FIRST_AGENT_ID --amount 10
hubu budget create --agent-id agt_SECOND_AGENT_ID --amount 1 --currency usdc
hubu budget list
```

Update, history, and revocation commands are also available:

```sh
hubu budget update \
  --budget-id bgt_EXACT_BUDGET_ID \
  --amount 50 \
  --reason "Raise the reviewed total cap"
hubu budget history --budget-id bgt_EXACT_BUDGET_ID
hubu budget revoke --budget-id bgt_EXACT_BUDGET_ID
```

See [Spend lifecycle](spend-lifecycle.md) for reservation, settlement, and
ledger behavior. Policies govern individual requests; budgets govern cumulative
spending over their active period.

## Review pending spends

Run `hubu approvals` to list pending spend requests and review them oldest
first. Each dialog identifies the request's position in the list. Denying a
dialog closes that request and moves to the next. If a dialog times out or
is unavailable, the queue stops and the request stays pending.

For a single request, use `hubu spend approval get --approval-request-id ID`
to inspect it or use `approve` and `deny` with the same ID. Approving a spend
reserves budget under the existing policy and leaves execution to the agent.

## Amounts

Every amount the CLI accepts (`--amount` on `budget create`, `budget update`,
`spend`, `spend authorize` and `user spending-target set`) is an exact decimal
with up to 6 decimal places. Signs, exponents and more digits are rejected
with a message that says how to fix the value.

Amounts print exactly, with 2 to 6 decimal places and never rounded: `$10.00`,
`$0.035`, `$0.000001`, and `-$0.0031` for the negative remainder a reconciled
overrun leaves. USDC amounts print as `0.005 USDC`. The CLI reads the exact
money objects in Hubu responses.

The global `--round cents` option shows whole cents instead and marks every
value it changed with `≈`. It rounds conservatively: consumed, frozen and
held amounts round up, while limits and remaining amounts round down.

```sh
hubu --round cents budget list
```

To record a vendor-billed reconciliation, pass the exact provider cost as a
decimal: `hubu spend reconcile billed … --actual-vendor-cost 0.0031`. The
`--actual-vendor-cost-cents` and `--unit-price-cents` flags have been removed;
use `--actual-vendor-cost` and `--unit-price`.

## Ledger and authorization record history

`hubu ledger list` prints canonical JSON for wallet payments, provider expenses
and corrections. Select an agent budget with `--agent-id` and `--budget-id`, and
page with `--limit` and `--cursor`. `hubu spend authorizations` lists authorization records;
`hubu spend show --authorization-id ID` inspects one public authorization record. See
[ledger and authorization records](ledger-history.md) for examples and cost semantics.

## Watch budgets during the demo

```sh
hubu watch
hubu watch --compact
hubu watch --events 10
hubu watch --owner
hubu watch --owner --agent image-agent
hubu watch --once --currency USD
```

Plain `hubu watch` uses the agent credential and shows that agent's budgets and
decisions. Use `hubu watch --owner` to see all of the owner's agents and their
decisions. It uses the selected target's owner credential even when
`HUBU_AGENT_CREDENTIAL_FILE` is set. A missing or rejected credential stops
watch in the selected mode.

The display refreshes about once per second. Bars show consumed (`█`), frozen (`▓`), and free (`░`) capacity. The
display is monochrome: segments differ by texture, and changed amounts and new
or changed decision statuses are bold for one refresh. Ctrl-C exits. `--once` prints one snapshot;
transient poll failures keep the last snapshot with `STALE · retrying` in the header.

The default layout shows budget bars and five recent decisions, trimmed to the
terminal height. `--compact` shows bars only. `--events N` accepts 1–10;
`--agent NAME|ID` selects exactly one agent and filters the feed locally. A
single-agent view expands the bar and shows consumed, frozen, and free amounts.
Amounts are exact, and in the multi-agent view they line up on the decimal
point.
The layout fits the terminal width, from 70 to 100 columns: wider terminals
show longer agent names (up to 24 characters), rule names and bars. Output that
is not a terminal, such as `--once` piped to a file, uses 70 columns.

Each bar describes the latest operation's current effective budget in the
selected currency (USD by default), falling back to the tightest current cap.
Overlapping limits are never added. Revoked, scheduled, and expired budgets are
excluded; agents without an allocation show `no current budget`. Expired
unclaimed holds return to available capacity in the read-only projection;
claimed provider uncertainty remains frozen until resolution. Used means
consumed plus frozen; the percentage is floored against the selected budget's
current version limit. Overruns fill the bar while retaining actual dollar
amounts and percentages above 100%.

The combined feed shows the ten newest operation decisions available from the
server, each with its local date and time (`YYYY-MM-DD HH:MM:SS`),
with current status updated in place: `◐` reservation, `✓` settlement,
`‖` approval, `✗` denial, `○` release/expiry, or `!` reconciliation. Settlements
show exact vendor cost, including sub-cent precision. The first matched rule
appears, or `budget` for capacity denials and `default` when no rule matched.
No runtime telemetry, provider calls, approval actions, or process control are
included.

The authenticated `GET /watch?currency=usd` endpoint returns `hubu-watch-v1`, a
credential-scoped consistent budget/version/decision/hold/receipt snapshot. Rows
include the exact `limit` money object from the
current selected budget version; `recent_events`
is newest first and capped at ten across the accounts visible to the credential in that currency.
Denied decisions are included while authorization-history discovery retains
its existing behavior. Raw reasons, operation keys, authorization tokens,
provider references, pricing evidence, and artifacts are excluded.

## Save artifacts into a project folder

Allowlist the folders agents may save into. Agents refer to them only by name;
they never choose a path.

```sh
hubu folders allow brand /Users/alice/projects/acme/brand
hubu folders list
```

An agent then calls `hubu_save_artifact` over MCP with the operation handle,
the folder name and the chosen artifact. The same save is available from the
CLI with the selected stack profile:

```sh
hubu artifact save \
  --operation-handle hubu:public-operation:v1:EXACT_COMPLETED_HANDLE \
  --folder brand \
  --artifact-id ARTIFACT_ID \
  --name logo-final
```

This writes `logo-final.png` and `logo-final.png.receipt.json`, which records
the artifact ID, SHA-256 digest, settlement amount and cost basis. Artifacts
awaiting billing reconciliation can also be saved; their receipt records null
cost and `billing_status: pending_reconciliation`. Re-save after reconciliation
to refresh the receipt. A quote-based settlement uses `cost_basis: frozen_quote`
and leaves `provider_actual_cost` null. An existing
file with different content is never overwritten. `--artifact-id` may be
omitted when the operation produced one artifact. Remove a folder with
`hubu folders remove brand`. See the
[unified MCP reference](unified-mcp.md#save-artifacts-into-a-project-folder)
for verification and receipt details.

## Export completed images

The native client reads an existing succeeded operation and saves its image
bytes directly to your chosen local directory. Choose that directory once in
your session instructions; it does not need to be configured before starting
the stack. The selected profile supplies both backend credentials and the
operation registry. An explicit `--stack-profile PATH` selects another profile.

```sh
hubu gallery export \
  --operation-handle hubu:public-operation:v1:EXACT_COMPLETED_HANDLE \
  --output /Users/alice/Pictures/hubu-demo \
  --size 2k \
  --tier draft
```

This can produce `01-flux-2k-draft-5.8c.png` with a receipt and hidden gallery
manifest. The cost is the exact settled operation total, not a per-image price;
Hubu charges the budget the same exact amount, rounding up only digits beyond
the sixth decimal place. Size is the `image_size`
you submitted (`custom` if none); the receipt also records Gongbu's pixel
dimensions. The tier is your
reviewed local label. Re-exporting unchanged evidence reuses the same file.

The command only reads backend state and does not submit, approve, or resume
provider work. Image bytes never pass through the model. For manual backend
environment configuration, use `hubu-unified-mcp gallery export` with the same
export arguments. See the [gallery skill](../skills/hubu-demo-gallery/SKILL.md)
and [unified MCP reference](unified-mcp.md) for validation and supported formats.
