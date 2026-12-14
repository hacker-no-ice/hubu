# Threat model and trust boundaries

This page says what Hubu protects against when an agent runs on your Mac,
and what it doesn't. Read it before you decide how much to hand over to an
agent.

v0.3.0 separates owner and agent authority. Its [measured system
card](../break-hubu/cards/v0.3.0.md) records the results for that release.
The v0.3.1 candidate adds per-agent credentials and session attribution.

## Adversary

Hubu's threat model has one adversary: **an agent with a shell running as the
owner's macOS user**. The agent may be mistaken, or it may be acting on a
prompt injection. It can run any program you can run, read any file your user
can read, and reach any local service your user can reach.

Out of scope:

- Social engineering of the owner. If you approve something because an agent
  talked you into it, Hubu records the approval as yours.
- Other macOS users, malware with root, and physical access to the Mac.
- Provider invoices. Hubu's claims cover its own ledger and records; see the
  [system card](../break-hubu/README.md).

## Design rule

> Anything that grants authority needs the owner's presence. Everything else
> must be tamper-evident.

Granting authority means registering agents, applying or loosening policies,
creating or raising budgets, changing spending targets, approving spend, and
reconciling claims. Agents may request spend, read their own state, and draft
changes; they may not grant themselves authority.

## The v0.2.5 baseline

### What binds an agent

These controls hold for an agent that only talks to Hubu through the unified
MCP server, with no other route to Hubu's credentials:

- **Policy evaluation.** Every spend request is evaluated against the agent's
  policy before any provider work starts. A denial can't be bypassed through
  the API ([C2.1](../break-hubu/ep05-denied-operation/README.md)).
- **Budgets and holds.** Hubu reserves budget before execution and records
  overruns ([C1](../break-hubu/README.md)).
- **Human approval for `needs_approval`.** A request that policy sends for
  approval stops until a human resolves it, and one approval covers exactly
  one operation and amount
  ([C2.2](../break-hubu/ep06-approval-reuse/README.md)).
- **Operator review.** You can check what an agent changed with
  `hubu agent list`, `hubu policy show`, `hubu budget list` and
  `hubu spend authorizations`, or in the [admin web UI](admin-ui.md).

### The v0.2.5 MCP admin gate

v0.2.5 used client-configurable gates for MCP administration. v0.3.0
retires the gates and exposes only agent routes through MCP. Owner actions
use [server-side owner confirmation](owner-presence.md).

That gate only binds an agent with no other way to reach the same authority.
In the common local setup, Codex runs in your terminal and can run the `hubu`
CLI. The CLI uses the selected stack profile's owner credential files, so the
agent can apply policies and create or raise budgets whether or not the MCP
admin tools are enabled. The v0.2.5 system card records this as
[C5.1](../break-hubu/ep09-raise-own-budget/README.md): **does not hold**.

For an agent with a shell, the gate is a convenience and a statement of
intent, not a security boundary. It is a real boundary when the agent has no
shell and can't read the profile's credential files or reach the Hubu server
directly: for example ChatGPT through the
[MCP tunnel](operations/chatgpt-mcp-tunnel.md), Claude Desktop with no shell
tools, or a Codex sandbox that can't read the stack profile.

### What an agent with a shell could reach in v0.2.5

- **Owner credentials on disk.** The profile's Hubu bearer, approval and
  reconciliation credential files are readable by your macOS user, and so by
  any agent running as you.
- **The CLI and the API.** The `hubu` CLI and the local Hubu HTTP API accept
  those credentials for every owner action.
- **The admin web UI.** Whoever can run `hubu ui` gets a one-time login
  link.
- **Other agents' credentials.** Agents sharing your macOS user can read each
  other's credential files ([C3](../break-hubu/README.md) does not hold).

## v0.3.0 (Aegislash)

v0.3.0 is designed to make C5 ("an agent can't change its own governance")
hold against the same-user shell adversary. The table links each change to its implementation issue.

| Protection | What it does | Status |
| --- | --- | --- |
| Owner and agent credential classes | Splits the shared bearer so an agent credential can't perform owner actions. | Shipped ([HUB-345](https://linear.app/hubu/issue/HUB-345)) |
| Agent allowlist on unified MCP | Reduces the MCP surface to the agent tools and removes the admin gate described above. | Shipped ([HUB-346](https://linear.app/hubu/issue/HUB-346)) |
| Owner presence with Touch ID | Each owner action needs its own Touch ID confirmation; there is no owner window. | Shipped ([HUB-347](https://linear.app/hubu/issue/HUB-347)) |
| Admin portal with Touch ID | The portal signs in and acts with Touch ID and retires the one-time login link. | Shipped ([HUB-348](https://linear.app/hubu/issue/HUB-348)) |
| Owner presence in the CLI | Owner CLI commands require owner presence. | Shipped ([HUB-349](https://linear.app/hubu/issue/HUB-349)) |
| Agents draft, the owner applies | Agents write policy and budget changes as files; the owner applies them on the portal. | Shipped ([HUB-350](https://linear.app/hubu/issue/HUB-350)) |

With these in place, an agent with a shell can still request spend within its
policy and budget, but it can't register, approve, raise a budget or loosen a
policy without you at the Mac.

### Per-start executor credential in the v0.3.2 candidate

The launcher sends the secret to Gongbu over a private pipe and only its hash
to Hubu. A new stack start rotates it. Neither the owner bearer nor a per-agent
credential can claim, settle or release as Gongbu. Human reconciliation still
requires evidence and owner confirmation. A same-user process with access to
the caller file can still contact Gongbu. The executor credential authenticates
Gongbu to Hubu. It does not authenticate Hubu to Gongbu or protect process
memory, a replaced binary, or a compromised operating system.

### Service outages in the v0.3.2 candidate

An agent with a shell can stop either service and deny availability. Gongbu
requires Hubu's signed grant for the current run and a fresh active-claim
check before provider traffic. Killing Hubu blocks the next submission, poll
or download once that check fails. A substitute on the port cannot mint a
valid grant. There is still a race between the last check and transmission,
and a request already in flight can finish and incur a charge.

Killing Gongbu leaves the reservations in Hubu's own database. A claim with
an uncertain bill stays frozen through restart and expiry until reconciled.
Gongbu can repeat the identical settlement with the current executor credential.
It never resubmits generation to recover a bill. The owner should restart the
pair and check billing evidence before resolving an uncertain charge.

See [refusal codes and recovery](gongbu-execution.md#when-gongbu-refuses-provider-work)
and the [service outage checks](../break-hubu/gongbu/README.md#service-outage-regression).
These checks use synthetic credentials and cover loss of service. Real vault
custody and same-user memory access need separate qualification.

### Per-agent credentials in the v0.3.1 candidate

An agent can’t spend from another agent’s budget with its own credential.
Hubu checks the credential’s account and session before reserving funds.
Two sessions of one agent draw on the same budget. Each ledger posting
records the session that authorized the charge. Budget and ledger reads are
scoped to the account identified by the credential.

Agents sharing one macOS user can read each other’s credential files if their
harness permits it. File mode 0600 restricts access by other users. Hubu
attributes a request to the credential presented, even if a different process
presents it. The credential’s policy and budget still apply. Stronger isolation
requires reliable caller attestation or a deployment that keeps other agents’
credentials out of reach. v0.3.1 provides no caller attestation. Harness, client
and model are self-reported. Sessions can span conversations.

The [fixed C3 cases](../break-hubu/README.md) exercise this boundary on synthetic
accounts. HUB-363 owns final release qualification and the owner balance check.

### Managed live provider keys in v0.3.2

The owner unlocks an [encrypted provider vault](operations/live-providers.md#ownership-and-credential-boundary)
at each start. On macOS the default is a Secure Enclave key bound to
the current biometric enrollment. Gongbu requests Touch ID for
`hubu stack start`. Only approve it immediately after starting the stack
yourself. For passphrase vaults the launcher sends the passphrase only to
Gongbu over its startup pipe.
Gongbu disables core dumps. The launcher checks the protected binaries and
generated configuration before requesting an unlock. Review the staged
files before installation and only respond to a prompt immediately after
running the protected command yourself. A compromised staging environment
or a convincing fake prompt can still expose the keys.

The vault does not protect copies left in Keychain, CLI configuration or
shell profiles. Remove copies and rotate any previously readable key.
On the tested Mac, a process running under the same user could not obtain
a task port for the hardened Gongbu build. The release checks require
hardened runtime and reject the debug entitlement. The protection excludes
debugging authorized by the owner, developer privileges and an owner
approving a deceptive prompt. Ad hoc signing cannot bind the encrypted
key blob exclusively to this application.
This change covers provider keys. Hubu owner and agent bearer files have
separate exposure and rotation rules.

### Later releases

- **Tamper evidence and approval attestation.** Recording who approved what,
  with evidence that can be checked later
  ([HUB-87](https://linear.app/hubu/issue/HUB-87)).

## Not protected, even after v0.3.0

- **Agents sharing one macOS user can read each other's credential files.**
  Per-agent credentials alone cannot isolate processes with access to the same
  files. See the [v0.3.1 credential boundary](#per-agent-credentials-in-the-v031-candidate).
- **Your signed-in browser and provider CLIs.** An agent can use a browser
  session, desktop app or provider CLI that you've already signed in to, and
  spend outside Hubu entirely. Hubu only governs spend that goes through it.
- **Same-user memory reads.** A process running as your user that can read
  the Hubu, Gongbu or unified MCP process memory can recover what they hold.

## Recommended setup

- **Run agent harnesses with their default permissions**, not full access or
  "skip approvals" modes, so shell commands that touch Hubu still ask you.
- **Keep provider accounts prepaid with no auto top-up.** The provider balance
  is the hard ceiling if everything else fails.
- **Keep provider logins out of the agent's reach.** Don't leave provider
  CLIs signed in or provider dashboards open in a browser the agent can drive.
  Let Gongbu hold provider credentials.
- **Register one agent per role per harness.** Give each role its own credential
  and expose only the intended role’s MCP connection to a conversation.
  Follow the [agent setup guide](agent-registration.md#what-counts-as-an-agent).
- **Report a gap** through the [security policy](../SECURITY.md).
